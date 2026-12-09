//! Explicit offline user file workflow, separate from the model loop.
use anyhow::{Context, Result, bail, ensure};
use nib::tools::files::{ReadOptions, WorkspacePaths, inspection};
use serde::Serialize;
use std::{
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
};

const USAGE: &str = "Usage:
  nib files <absolute-workspace> read <file> [<offset> <limit>]
  nib files <absolute-workspace> tail <file> <lines>
  nib files <absolute-workspace> diff <before> <after>
  nib files <absolute-workspace> replace <target> <candidate>
Relative files, UTF-8 text only (256 KiB each). Use a trusted, stable workspace.
Replace requires terminal confirmation; rollback is available until the command exits.";

fn number(arg: &str) -> Result<usize> {
    arg.parse()
        .context("expected a positive line number or count")
}

fn emit(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    use std::fmt::Write as _;
    let mut safe = String::new();
    for c in serde_json::to_string(value)?.chars() {
        if c.is_control() {
            write!(safe, "\\u{:04x}", c as u32)?;
        } else {
            safe.push(c);
        }
    }
    writeln!(out, "{safe}")?;
    Ok(())
}

fn confirm(
    input: &mut impl BufRead,
    out: &mut impl Write,
    prompt: &str,
    word: &str,
) -> Result<bool> {
    writeln!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(line.trim() == word)
}

pub fn run(args: &[String]) -> Result<()> {
    run_inner(args).map_err(|error| {
        use std::fmt::Write as _;
        let mut safe = String::new();
        for c in format!("{error:#}").chars() {
            if c.is_control() && c != '\n' {
                write!(safe, "\\u{{{:x}}}", c as u32).expect("writing to String");
            } else {
                safe.push(c);
            }
        }
        anyhow::anyhow!("{safe}")
    })
}

fn run_inner(args: &[String]) -> Result<()> {
    let [root, operation, rest @ ..] = args else {
        bail!("{USAGE}")
    };
    let root = Path::new(root);
    ensure!(root.is_absolute(), "explicit absolute workspace required");
    let paths = WorkspacePaths::new(root, &[])?;
    let mut out = io::stdout().lock();
    match (operation.as_str(), rest) {
        ("read", [file]) => emit(
            &mut out,
            &inspection::read_page(&paths, Path::new(file), ReadOptions::default())?,
        ),
        ("read", [file, offset, limit]) => emit(
            &mut out,
            &inspection::read_page(
                &paths,
                Path::new(file),
                ReadOptions {
                    offset: Some(number(offset)?),
                    limit: Some(number(limit)?),
                    tail: None,
                },
            )?,
        ),
        ("tail", [file, count]) => emit(
            &mut out,
            &inspection::read_page(
                &paths,
                Path::new(file),
                ReadOptions {
                    tail: Some(number(count)?),
                    ..Default::default()
                },
            )?,
        ),
        ("diff", [before, after]) => emit(
            &mut out,
            &inspection::diff_preview(&paths, Path::new(before), Path::new(after))?,
        ),
        ("replace", [target, candidate]) => {
            ensure!(
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                "replace requires an interactive terminal"
            );
            let replacement =
                inspection::Replacement::prepare(&paths, Path::new(target), Path::new(candidate))?;
            let preview = replacement.preview();
            emit(&mut out, &preview)?;
            if preview.identical {
                writeln!(out, "Identical files; no change.")?;
                return Ok(());
            }
            let mut input = io::stdin().lock();
            if !confirm(
                &mut input,
                &mut out,
                "Type apply to replace the target with the previewed candidate bytes; anything else cancels. Preview can be truncated.",
                "apply",
            )? {
                writeln!(out, "No change.")?;
                return Ok(());
            }
            let applied = replacement.apply()?;
            if confirm(
                &mut input,
                &mut out,
                "Applied. Type undo to restore the original now; anything else (including EOF) keeps the change. No rollback is stored after exit.",
                "undo",
            )? {
                applied.rollback()?;
                writeln!(out, "Restored.")?;
            } else {
                writeln!(out, "Kept.")?;
            }
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}
