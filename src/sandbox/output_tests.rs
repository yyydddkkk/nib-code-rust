//! Explicit-budget tests at the existing preview boundary, with no host bindings.
use super::*;
use crate::config::{FileConfig, Limits};
use crate::sandbox::{End, RunRecord, RunResult, run};
use std::sync::{Arc, atomic::AtomicBool};

fn record(code: &str) -> RunRecord {
    run(code, Arc::new(AtomicBool::new(false)))
}

fn configured(bytes: usize) -> usize {
    let config = FileConfig::parse(&format!("[limits]\nrun_output_bytes = {bytes}")).unwrap();
    usize::try_from(config.limits.run_output_bytes).unwrap()
}

fn assert_budget(p: &RunResult, budget: usize) {
    let bytes = p.logs.len()
        + p.value.as_ref().map_or(0, |v| v.len() + "result: ".len())
        + p.error.as_ref().map_or(0, String::len);
    assert!(bytes <= budget, "{bytes} > {budget}");
}

#[test]
fn configured_display_budget_leaves_js_data_and_record_intact() {
    let r = record("let s='x'.repeat(24*1024); if(Object.keys(tools).length) throw 'host'; s");
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.calls.count, 0);
    let full = format!("\"{}\"", "x".repeat(24 * 1024));
    assert_eq!(r.value.as_deref(), Some(full.as_str()));
    let before = serde_json::to_value(&r).unwrap();
    let small = r.preview_with_budget(configured(16 * 1024));
    assert_budget(&small, 16 * 1024);
    assert!(small.ok && small.truncated);
    assert!(small.value.unwrap().contains("bytes omitted"));
    let default = usize::try_from(Limits::default().run_output_bytes).unwrap();
    let large = r.preview_with_budget(default);
    assert_budget(&large, default);
    assert!(large.ok && !large.truncated);
    assert_eq!(large.value.as_deref(), Some(full.as_str()));
    assert_eq!(
        serde_json::to_value(r.preview()).unwrap(),
        serde_json::to_value(large).unwrap()
    );
    assert_eq!(serde_json::to_value(&r).unwrap(), before);
}

#[test]
fn exact_byte_boundaries_for_console_result_and_error() {
    for budget in [
        configured(16 * 1024),
        configured(32 * 1024),
        configured(128 * 1024),
    ] {
        for size in [budget - 1, budget, budget + 1] {
            for (kind, code) in [
                ("console", format!("console.log('z'.repeat({}));", size - 1)),
                ("result", format!("'z'.repeat({});", size - 10)),
                ("error", format!("throw 'z'.repeat({size});")),
            ] {
                let r = record(&code);
                let p = r.preview_with_budget(budget);
                assert_budget(&p, budget);
                let text = match kind {
                    "console" => p.logs.as_str(),
                    "result" => p.value.as_deref().unwrap(),
                    _ => p.error.as_deref().unwrap(),
                };
                assert_eq!(p.ok, kind != "error");
                assert_eq!(p.truncated, size > budget);
                if size <= budget {
                    assert_eq!(text.len() + if kind == "result" { 8 } else { 0 }, size);
                    assert!(!text.contains("bytes omitted"));
                } else {
                    assert!(text.contains("bytes omitted"));
                }
            }
        }
    }
}

#[test]
fn labeled_console_entries_keep_true_tail_and_exact_omissions() {
    let r = record(
        "console.log('left', {n:1}, 'a\\nb'); console.warn('middle:' + '你😀'.repeat(30000) + ':middle-end'); console.error('right');",
    );
    assert_eq!(r.console.count, 3);
    assert!(!r.console.full_truncated);
    let full_bytes = "middle::middle-end\n".len() + 7 * 30000;
    for budget in [configured(16384), configured(32768)] {
        let p = r.preview_with_budget(budget);
        assert_budget(&p, budget);
        assert!(p.truncated);
        assert!(p.logs.starts_with(
            "[entry 1 of 3 (console)]\nleft {\"n\":1} a\nb\n[entry 2 of 3 (console)]\nmiddle:"
        ));
        assert!(
            p.logs
                .ends_with(":middle-end\n[entry 3 of 3 (console)]\nright\n")
        );
        let shown = "middle::middle-end\n".len()
            + p.logs.matches('你').count() * 3
            + p.logs.matches('😀').count() * 4;
        assert!(p.logs.contains(&format!(
            "[{} of {full_bytes} bytes omitted]",
            full_bytes - shown
        )));
    }
}

#[test]
fn completion_and_errors_use_large_configured_budget_not_console_entry_cap() {
    for kind in ["result", "error"] {
        let r = record(if kind == "result" {
            "console.log('label'); 'start-' + '你😀'.repeat(30000) + '-end'"
        } else {
            "console.log('label'); throw 'start-' + '你😀'.repeat(30000) + '-end'"
        });
        let full = r.value.as_ref().or(r.error.as_ref()).unwrap();
        assert!(full.len() > 128 * 1024);
        let small = r.preview_with_budget(configured(16384));
        let big = r.preview_with_budget(configured(128 * 1024));
        for (p, budget) in [(&small, 16384), (&big, 128 * 1024)] {
            assert_budget(p, budget);
            assert!(p.truncated);
            assert!(p.logs.contains("label"));
            let v = p.value.as_ref().or(p.error.as_ref()).unwrap();
            assert!(v.starts_with(&format!("[entry 2 of 2 ({kind})]\n")));
            assert!(v.contains("start-"));
            assert!(v.contains("-end"));
            let shown =
                full.len() - 7 * 30000 + 3 * v.matches('你').count() + 4 * v.matches('😀').count();
            assert!(v.contains(&format!(
                "[{} of {} bytes omitted]",
                full.len() - shown,
                full.len()
            )));
        }
        let big_text = big.value.or(big.error).unwrap();
        assert!(big_text.len() > 120 * 1024);
        let full_preview = r.preview_with_budget(configured(16 * 1024 * 1024));
        assert!(!full_preview.truncated);
        assert_eq!(
            full_preview.value.or(full_preview.error).as_ref(),
            Some(full)
        );
    }
}

#[test]
fn many_calls_keep_numbering_and_completion_at_minimum_configured_budget() {
    for calls in [64, 65, 66, 10000] {
        let r = record(&format!(
            "for(let i=0;i<{calls};i++) console.log('call-'+i+':'+ '😀'.repeat(100)); 'RESULT-SENTINEL'"
        ));
        assert_eq!(r.console.count, calls);
        let p = r.preview_with_budget(configured(16384));
        assert_budget(&p, 16384);
        assert!(p.truncated);
        assert!(p.logs.contains("call-0:"));
        assert!(p.logs.contains(&format!("call-{}:", calls - 1)));
        assert_eq!(
            p.value.unwrap(),
            format!(
                "[entry {} of {} (result)]\n\"RESULT-SENTINEL\"\n",
                calls + 1,
                calls + 1
            )
        );
    }
}

#[test]
fn utf8_full_capture_stops_at_prefix_without_resuming_and_keeps_tail() {
    let mut c = Capture::default();
    let prefix = "x".repeat(FULL_BYTES - 1);
    c.append(&prefix);
    c.append("😀tail");
    c.append("last\n");
    assert_eq!(c.full, prefix);
    assert!(c.full_truncated);
    assert_eq!(c.bytes, FULL_BYTES - 1 + "😀taillast\n".len());
    let (logs, value, truncated) =
        c.preview(Some(("result", "done")), configured(FULL_BYTES), false);
    assert!(truncated);
    assert!(logs.ends_with("last\n"));
    assert!(logs.contains("😀tail"));
    assert!(logs.len() + value.unwrap().len() + 8 <= FULL_BYTES);
}

#[test]
fn line_markers_count_real_and_escaped_newlines() {
    for (text, start, end, expected) in [
        ("a\nbb\ncc\nd", 3, 7, " · lines 2–3"),
        (r#""a\nbb\ncc\nd""#, 5, 12, " · lines 2–3"),
        (r#""a\\nbbbbb""#, 3, 8, ""),
        (r"a\nb\nc\nd", 2, 8, ""),
        ("abc\ndef", 4, 6, ""),
        ("abc\ndef", 1, 5, " · lines 1–2"),
        ("a\nb\nc", 2, 5, " · lines 2–3"),
    ] {
        assert_eq!(omitted_lines(text, start, end), expected);
    }
    let r = record("'row number\\n'.repeat(12000)");
    let p = r.preview_with_budget(configured(32768));
    assert_budget(&p, 32768);
    assert!(p.value.unwrap().contains(" · lines "));
}

#[test]
fn tiny_internal_budgets_and_utf8_cuts_are_bounded() {
    for symbol in ["你", "😀"] {
        let text = format!("HEAD-{symbol}{symbol}{symbol}-TAIL\n");
        for keep in 0..text.len() {
            let (head, tail) = split(&text, keep);
            assert!(head.len() + tail.len() <= keep);
            assert!(text.starts_with(head) && text.ends_with(tail));
        }
        let mut c = Capture::default();
        c.append(&text.repeat(100));
        for budget in 0..400 {
            let (logs, completion, _) = c.preview(Some(("result", &text)), budget, false);
            assert!(logs.len() + completion.map_or(0, |v| v.len() + 8) <= budget);
        }
    }
}

#[test]
fn masks_before_capture_and_budget_without_changing_raw_record() {
    let r = record(
        "let t='ghp_'+'a'.repeat(36); console.log('x'.repeat(32750)+' '+t+' '+'y'.repeat(32750)); console.log('tail'); ({key:'\\n'+t})",
    );
    let token = format!("ghp_{}", "a".repeat(36));
    assert!(r.console.full.contains(&token));
    let visible = r.console.presentation();
    assert!(!visible.full.contains(&token));
    assert_eq!(
        visible.bytes,
        r.console.bytes - token.len() + "[REDACTED]".len()
    );
    assert!(visible.full.contains("[REDACTED]"));
    for budget in [16 * 1024, 32 * 1024, 128 * 1024] {
        let preview = r.preview_with_budget(budget);
        assert_budget(&preview, budget);
        assert!(!preview.display().contains(&token));
        assert!(!preview.display().contains("ghp_"));
        assert!(preview.display().contains("tail"));
        assert!(preview.value.unwrap().contains("[REDACTED]"));
    }
    let raw = r.preview_with_policy(128 * 1024, false);
    assert!(raw.display().contains(&token));
    assert!(r.into_pure_result().unwrap().console.contains(&token));
}
