//! Offline integration driver for the file slice, not a product CLI.
use anyhow::{Context, Result};
use nib::tools::{
    files::{RunFiles, Workspace},
    search::{self, GrepOptions},
    undo::{UndoHistory, UndoTurn},
};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
};

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().with_context(|| format!("missing {key}"))
}
fn path(v: &Value) -> &Path {
    Path::new(v["path"].as_str().unwrap_or("."))
}
fn number(v: &Value, key: &str, default: usize) -> usize {
    v[key].as_u64().map_or(default, |n| n as usize)
}
fn flag(v: &Value, key: &str) -> bool {
    v[key].as_bool().unwrap_or(false)
}
fn dispatch(run: &RunFiles, turn: Option<&Mutex<UndoTurn>>, v: &Value) -> Result<Value> {
    Ok(match string(v, "op")? {
        "read" => json!(run.read(path(v), serde_json::from_value(v.clone())?)?),
        "write" => json!(run.write(path(v), string(v, "content")?, turn)?),
        "edit" => json!(run.edit(
            path(v),
            string(v, "old_text")?,
            string(v, "new_text")?,
            flag(v, "all"),
            turn
        )?),
        "changes" => json!(run.take_changes()),
        "glob" => json!(search::glob(
            run,
            string(v, "pattern")?,
            path(v),
            number(v, "limit", 1000)
        )?),
        "grep" => json!(search::grep(
            run,
            GrepOptions {
                pattern: string(v, "pattern")?,
                path: path(v),
                glob: v["glob"].as_str(),
                ignore_case: flag(v, "ignore_case"),
                literal: flag(v, "literal"),
                context: number(v, "context", 0),
                limit: number(v, "limit", 100)
            }
        )?),
        other => anyhow::bail!("unknown operation {other}"),
    })
}
fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let root = PathBuf::from(args.next().context("explicit workspace required")?);
    let state = PathBuf::from(args.next().context("explicit state directory required")?);
    let denied = args.map(PathBuf::from).collect::<Vec<_>>();
    let workspace = Workspace::new(&root, &state, &denied)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut run = workspace.run(Path::new("."), cancel.clone())?;
    let mut history = UndoHistory::default();
    let mut turn = None;
    for line in io::stdin().lock().lines() {
        let v: Value = serde_json::from_str(&line?)?;
        let result = (|| -> Result<Value> {
            match string(&v, "op")? {
                "run" => {
                    run = workspace.run(path(&v), cancel.clone())?;
                    Ok(json!(null))
                }
                "begin" => {
                    anyhow::ensure!(turn.is_none(), "already active");
                    turn = Some(Mutex::new(UndoTurn::new(&state)));
                    Ok(json!(null))
                }
                "finish" => {
                    history.finish(turn.take().context("no active turn")?.into_inner().unwrap());
                    Ok(json!(null))
                }
                "undo" => {
                    anyhow::ensure!(turn.is_none(), "Turn active");
                    Ok(json!(history.undo(&workspace, &cancel)?))
                }
                _ => dispatch(&run, turn.as_ref(), &v),
            }
        })();
        let out = match result {
            Ok(value) => json!({"ok":value}),
            Err(e) => json!({"error":format!("{e:#}")}),
        };
        println!("{out}");
        io::stdout().flush()?;
    }
    Ok(())
}
