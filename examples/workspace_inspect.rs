//! Explicit offline file inspection; not a reference CLI subcommand or a model tool.
use anyhow::{Context, Result, bail, ensure};
use nib::tools::files::{ReadOptions, WorkspacePaths, inspection};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::Path,
};

const USAGE: &str = "Usage:\n  workspace_inspect <absolute-workspace> read <file> [<offset> <limit>]\n  workspace_inspect <absolute-workspace> tail <file> <lines>\n  workspace_inspect <absolute-workspace> diff <before-file> <after-file>\nAll file arguments are workspace-relative. Output is JSON. UTF-8 text only (256 KiB per file).";

fn number(arg: &str) -> Result<usize> {
    arg.parse()
        .context("expected a positive line number or count")
}

// JSON escapes C0 controls; also escape DEL and C1 controls for terminal display.
fn emit(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    use std::fmt::Write as _;
    let raw = serde_json::to_string(value)?;
    let mut safe = String::new();
    for c in raw.chars() {
        if c.is_control() {
            write!(safe, "\\u{:04x}", c as u32)?;
        } else {
            safe.push(c);
        }
    }
    writeln!(out, "{safe}")?;
    Ok(())
}

fn run(args: &[String]) -> Result<()> {
    let [root, operation, rest @ ..] = args else {
        bail!("{USAGE}")
    };
    let root = Path::new(root);
    ensure!(root.is_absolute(), "explicit absolute workspace required");
    let mut stdout = io::stdout().lock();
    match (operation.as_str(), rest) {
        ("read", [file]) => {
            let paths = WorkspacePaths::new(root, &[])?;
            emit(
                &mut stdout,
                &inspection::read_page(&paths, Path::new(file), ReadOptions::default())?,
            )
        }
        ("read", [file, offset, limit]) => {
            let options = ReadOptions {
                offset: Some(number(offset)?),
                limit: Some(number(limit)?),
                tail: None,
            };
            let paths = WorkspacePaths::new(root, &[])?;
            emit(
                &mut stdout,
                &inspection::read_page(&paths, Path::new(file), options)?,
            )
        }
        ("tail", [file, lines]) => {
            let options = ReadOptions {
                tail: Some(number(lines)?),
                ..Default::default()
            };
            let paths = WorkspacePaths::new(root, &[])?;
            emit(
                &mut stdout,
                &inspection::read_page(&paths, Path::new(file), options)?,
            )
        }
        ("diff", [before, after]) => {
            let paths = WorkspacePaths::new(root, &[])?;
            emit(
                &mut stdout,
                &inspection::diff_preview(&paths, Path::new(before), Path::new(after))?,
            )
        }
        _ => bail!("{USAGE}"),
    }
}

fn main() -> std::process::ExitCode {
    let result = (|| {
        let args = std::env::args_os()
            .skip(1)
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| anyhow::anyhow!("arguments must be UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?;
        if args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help") {
            println!("{USAGE}");
            return Ok(());
        }
        run(&args)
    })();
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let _ = emit(
                &mut io::stderr().lock(),
                &serde_json::json!({"error": format!("{error:#}")}),
            );
            std::process::ExitCode::FAILURE
        }
    }
}
