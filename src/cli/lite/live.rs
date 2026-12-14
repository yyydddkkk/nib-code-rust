//! Lite keeps no provider or model context alive between Turns. An owned
//! copy of this binary runs the normal ask --json path for each prompt.
use super::{Resume, Snapshot};
use anyhow::{Context, Result, ensure};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};
use serde_json::Value;
use std::{
    env,
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const LIMIT: usize = 16 * 1024;
const CLEAR: &str = "\r\x1b[2K";
const HELP: &str = "/help       List commands
/status     Show current configuration and saved Runs
/run N      Read output without re-executing the Run
/new        Start a new Session on the next prompt
/quit       Exit
Ctrl+C cancels the active Turn.";

struct Terminal {
    tty: bool,
    signal: Arc<AtomicUsize>,
    #[cfg(unix)]
    handlers: Vec<signal_hook::SigId>,
}

impl Terminal {
    fn new() -> Result<Self> {
        let mut term = Self {
            tty: io::stdin().is_terminal() && io::stdout().is_terminal(),
            signal: Arc::default(),
            #[cfg(unix)]
            handlers: Vec::new(),
        };
        #[cfg(unix)]
        for sig in [nix::libc::SIGINT, nix::libc::SIGTERM, nix::libc::SIGHUP] {
            term.handlers.push(signal_hook::flag::register_usize(
                sig,
                term.signal.clone(),
                sig as usize,
            )?);
        }
        if term.tty {
            terminal::enable_raw_mode()?;
        }
        Ok(term)
    }

    fn interrupted(&self) -> bool {
        self.signal.load(Ordering::Acquire) != 0
    }

    fn line(&self, out: &mut impl Write) -> Result<Option<String>> {
        write!(out, "nib > ")?;
        out.flush()?;
        if !self.tty {
            let mut bytes = Vec::new();
            let mut input = io::stdin().lock();
            if (&mut input)
                .take(LIMIT as u64 + 1)
                .read_until(b'\n', &mut bytes)?
                == 0
            {
                return Ok(None);
            }
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            ensure!(bytes.len() <= LIMIT, "Prompt exceeds the line limit");
            return Ok(Some(String::from_utf8(bytes)?));
        }
        let mut line = String::new();
        let mut cursor = 0;
        while !self.interrupted() {
            if !event::poll(Duration::from_millis(80))? {
                continue;
            }
            let Event::Key(k) = event::read()? else {
                continue;
            };
            if k.kind == KeyEventKind::Release {
                continue;
            }
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            match (k.code, ctrl) {
                (KeyCode::Enter, _) => {
                    write!(out, "\r\n")?;
                    return Ok(Some(line));
                }
                (KeyCode::Char('d'), true) if line.is_empty() => return Ok(None),
                (KeyCode::Char('c'), true) => {
                    #[cfg(unix)]
                    self.signal
                        .store(nix::libc::SIGINT as usize, Ordering::Release);
                    return Ok(None);
                }
                (KeyCode::Char('u'), true) => {
                    line.drain(..cursor);
                    cursor = 0;
                }
                (KeyCode::Home, _) | (KeyCode::Char('a'), true) => cursor = 0,
                (KeyCode::End, _) | (KeyCode::Char('e'), true) => cursor = line.len(),
                (KeyCode::Left | KeyCode::Backspace, _) => {
                    let previous = line[..cursor]
                        .grapheme_indices(true)
                        .next_back()
                        .map_or(0, |(n, _)| n);
                    if k.code == KeyCode::Backspace {
                        line.drain(previous..cursor);
                    }
                    cursor = previous;
                }
                (KeyCode::Right | KeyCode::Delete, _) => {
                    let next = cursor + line[cursor..].graphemes(true).next().map_or(0, str::len);
                    if k.code == KeyCode::Delete {
                        line.drain(cursor..next);
                    } else {
                        cursor = next;
                    }
                }
                (KeyCode::Char(ch), false)
                    if !ch.is_control() && line.len() + ch.len_utf8() <= LIMIT =>
                {
                    line.insert(cursor, ch);
                    cursor += ch.len_utf8();
                }
                _ => continue,
            }
            // Keep the input on one physical line even on narrow terminals.
            let width = usize::from(terminal::size()?.0).saturating_sub(7).max(1);
            let mut left = cursor;
            let mut space = width;
            for (i, g) in line[..cursor].grapheme_indices(true).rev() {
                let Some(n) = space.checked_sub(g.width()) else {
                    break;
                };
                left = i;
                space = n;
            }
            let mut right = cursor;
            for g in line[cursor..].graphemes(true) {
                let Some(n) = space.checked_sub(g.width()) else {
                    break;
                };
                right += g.len();
                space = n;
            }
            write!(out, "\r\x1b[6C\x1b[K{}", &line[left..right])?;
            let back = line[cursor..right].width();
            if back > 0 {
                write!(out, "\x1b[{back}D")?;
            }
            out.flush()?;
        }
        Ok(None)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.tty {
            let _ = terminal::disable_raw_mode();
        }
        #[cfg(unix)]
        for id in self.handlers.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

struct Worker(Child);

impl Worker {
    fn cancel(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        #[cfg(unix)]
        {
            use nix::{
                sys::signal::{Signal, kill},
                unistd::Pid,
            };
            let _ = kill(Pid::from_raw(self.0.id() as i32), Signal::SIGINT);
        }
        #[cfg(not(unix))]
        let _ = self.0.kill();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn print_line(out: &mut impl Write, text: &str, tty: bool) -> Result<()> {
    let text = crate::terminal_text(text);
    if tty {
        write!(out, "{}\r\n", text.replace('\n', "\r\n"))?;
    } else {
        writeln!(out, "{text}")?;
    }
    Ok(())
}

fn turn(
    term: &Terminal,
    selection: &mut Option<Resume>,
    prompt: &str,
    runs: &mut usize,
    out: &mut impl Write,
) -> Result<()> {
    let mut command = Command::new(env::current_exe()?);
    command.args(["ask", "--json"]);
    match selection.as_ref() {
        Some(Resume::Latest) => {
            command.arg("-c");
        }
        Some(Resume::Id(id)) => {
            command.args(["--resume", id]);
        }
        None => {}
    }
    let mut worker = Worker(
        command
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    worker
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())?;
    let stdout = worker.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(4);
    let reader = std::thread::Builder::new().spawn(move || -> Result<()> {
        let mut input = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            if crate::session::log::read_record(&mut input, &mut line)? == 0 {
                break;
            }
            ensure!(line.ends_with(b"\n"), "Incomplete Lite worker event");
            let event: Value = serde_json::from_slice(&line)?;
            if tx.send(event).is_err() {
                break;
            }
        }
        Ok(())
    })?;
    let mut canceled = None;
    let mut phase = "Waiting for model...";
    let mut since = Instant::now();
    let mut shown = None;
    let mut complete = false;
    loop {
        if canceled.is_none()
            && (term.interrupted()
                || (term.tty
                    && event::poll(Duration::ZERO)?
                    && matches!(event::read()?, Event::Key(k) if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL))))
        {
            worker.cancel();
            canceled = Some(Instant::now());
        }
        if canceled.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
            let _ = worker.0.kill();
        }
        let elapsed = since.elapsed();
        if term.tty
            && canceled.is_none()
            && elapsed >= Duration::from_millis(150)
            && shown != Some((phase, elapsed.as_secs()))
        {
            write!(out, "{CLEAR}{phase} · {}s", elapsed.as_secs())?;
            out.flush()?;
            shown = Some((phase, elapsed.as_secs()));
        }
        let ev = match rx.recv_timeout(Duration::from_millis(30)) {
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(ev) => ev,
        };
        if let Some(id) = ev["start"]["session_id"].as_str() {
            super::super::validate_session_id(id)
                .map_err(|_| anyhow::anyhow!("Invalid worker Session ID"))?;
            *selection = Some(Resume::Id(id.to_owned()));
        }
        if canceled.is_some() {
            continue;
        }
        if ev.get("run_start").is_some() {
            phase = "Running script...";
            since = Instant::now();
        }
        if let Some(run) = ev.get("run_end") {
            *runs += 1;
            if term.tty {
                write!(out, "{CLEAR}")?;
            }
            let names = run["tool_summary"]["counts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item["name"].as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let state = if run["ok"] == true {
                "completed"
            } else {
                "failed"
            };
            let detail = if names.is_empty() {
                String::new()
            } else {
                format!(" · {names}")
            };
            print_line(out, &format!("Run {runs} · {state}{detail}"), term.tty)?;
            if run["ok"] == false
                && let Some(line) = run["output"]
                    .as_str()
                    .and_then(|text| text.lines().find(|s| s.contains("Error:")))
            {
                print_line(out, line, term.tty)?;
            }
            phase = "Waiting for model...";
            since = Instant::now();
            shown = None;
        }
        if let Some(text) = ev["end"]["text"]
            .as_str()
            .or_else(|| ev["error"]["message"].as_str())
        {
            if term.tty {
                write!(out, "{CLEAR}")?;
            }
            print_line(out, text, term.tty)?;
            complete = true;
        }
    }
    reader
        .join()
        .map_err(|_| anyhow::anyhow!("Lite worker reader failed"))??;
    worker.0.wait()?;
    if canceled.is_some() {
        if term.tty {
            write!(out, "{CLEAR}")?;
        }
        print_line(out, "Canceled", term.tty)?;
    } else {
        ensure!(complete, "Worker ended before returning an answer");
    }
    Ok(())
}

pub(super) fn run(mut selection: Option<Resume>) -> Result<()> {
    let home = nib::config::home(&crate::runtime_env()?)?;
    let mut runs = if let Some(selected) = &selection {
        Snapshot::load_at(selected, &home)?.runs.len()
    } else {
        0
    };
    let term = Terminal::new()?;
    let mut out = io::stdout().lock();
    let mut banner = String::new();
    while let Some(line) = term.line(&mut out)? {
        let line = line.trim();
        if line == "/quit" {
            break;
        }
        let action = (|| -> Result<()> {
            match line {
                "" => return Ok(()),
                "/new" => {
                    selection = None;
                    runs = 0;
                    banner.clear();
                    print_line(&mut out, "New Session on next prompt", term.tty)?;
                }
                "/help" => print_line(&mut out, HELP, term.tty)?,
                _ if line == "/run" || line.starts_with("/run ") => {
                    let n = line
                        .strip_prefix("/run")
                        .unwrap()
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .context("Use /run N")?;
                    let selected = selection.as_ref().context("No runs in this session yet")?;
                    let saved = Snapshot::load_at(selected, &home)?;
                    let mut bytes = Vec::new();
                    saved.show(n, &mut bytes)?;
                    print_line(
                        &mut out,
                        std::str::from_utf8(&bytes)?.trim_end_matches('\n'),
                        term.tty,
                    )?;
                }
                _ if line.starts_with('/') && line != "/status" => {
                    print_line(&mut out, "Unknown Lite command; use /help", term.tty)?
                }
                _ => {
                    let env = crate::runtime_env()?;
                    let cfg = crate::effective_config(&env, None, None)?;
                    let effort = cfg.reasoning.chat_effort();
                    if line == "/status" {
                        let fast = if cfg.provider != "codex" {
                            "not supported"
                        } else if cfg.codex_fast {
                            "on"
                        } else {
                            "off"
                        };
                        print_line(
                            &mut out,
                            &format!(
                                "Provider: {}\nModel: {}\nEffort: {effort}\nFast: {fast}",
                                cfg.provider, cfg.model
                            ),
                            term.tty,
                        )?;
                        if !cfg.credential.source.available() {
                            print_line(&mut out, "Sign-in required", term.tty)?;
                        }
                        if let Some(selected) = &selection {
                            let saved = Snapshot::load_at(selected, &home)?;
                            let mut bytes = Vec::new();
                            saved.status(&mut bytes)?;
                            print_line(
                                &mut out,
                                std::str::from_utf8(&bytes)?.trim_end_matches('\n'),
                                term.tty,
                            )?;
                        }
                    } else {
                        let title = format!("{} · {} · effort {effort}", cfg.provider, cfg.model);
                        if title != banner {
                            print_line(&mut out, &title, term.tty)?;
                            banner = title;
                        }
                        out.flush()?;
                        turn(&term, &mut selection, line, &mut runs, &mut out)?;
                        print_line(&mut out, "", term.tty)?;
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = action {
            print_line(&mut out, &format!("nib: {e}"), term.tty)?;
        }
        if term.interrupted() {
            break;
        }
    }
    let signal = term.signal.load(Ordering::Acquire);
    drop(term);
    #[cfg(unix)]
    if signal != 0 {
        signal_hook::low_level::emulate_default_handler(signal as i32)?;
    }
    Ok(())
}
