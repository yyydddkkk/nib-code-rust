mod provider;
mod sandbox;
mod session;

use anyhow::{Context, Result, bail, ensure};
use provider::{ChatCompletions, Limits, StreamEvent};
use serde_json::{Value, json};
use session::{Session, SessionEvent, TurnStats};
use std::{
    env,
    io::{self, BufRead, IsTerminal, Read, Write},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

fn main() -> ExitCode {
    match entry() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn entry() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") if args.len() == 1 => {
            println!("nib-rust {}", env!("CARGO_PKG_VERSION"))
        }
        Some("--help" | "-h") if args.len() == 1 => println!(
            "nib-rust\n\nUsage: nib [ask [--json] [--effort <level>] [-c | --resume <id>] <prompt> | -c | --resume <id> | js <code> | --version]\n\nProvider: NIB_BASE_URL, NIB_MODEL, NIB_API_KEY"
        ),
        Some("js") if args.len() >= 2 => {
            let result = sandbox::run(&args[1..].join(" "));
            println!("{}", serde_json::to_string(&result)?);
            if !result.ok {
                bail!("Run failed");
            }
        }
        Some("ask") => {
            let options = AskOptions::parse(&args[1..])?;
            let cancel = cancellation()?;
            let connected = connect(options.effort.as_deref(), options.resume.as_ref());
            let (mut session, effort) = match connected {
                Ok(value) => value,
                Err(error) if options.json => {
                    emit(
                        json!({"error": {"message": error.to_string(), "usage": provider::Usage::default(), "steps": 0}}),
                    );
                    std::process::exit(1);
                }
                Err(error) => return Err(error),
            };
            if options.json {
                emit(json!({"start": {"session_id": session.id()}}));
            }
            let mut stats = TurnStats::default();
            let answer = session.turn(options.prompt, &cancel, &mut stats, |event| {
                if options.json {
                    json_event(event, &effort);
                } else {
                    show_session_event(event);
                }
            });
            match answer {
                Ok(answer) if options.json => emit(
                    json!({"end": {"text": answer, "usage": stats.usage, "steps": stats.steps, "timing":stats.timing}}),
                ),
                Ok(answer) => println!("{}", terminal_text(&answer)),
                Err(error) if options.json => {
                    emit(
                        json!({"error": {"message": format!("{error:#}"), "usage": stats.usage, "steps": stats.steps, "timing":stats.timing}}),
                    );
                    std::process::exit(1);
                }
                Err(error) => return Err(error),
            }
        }
        None => interactive(connect(None, None)?.0, cancellation()?)?,
        Some("-c" | "--continue") if args.len() == 1 => {
            interactive(connect(None, Some(&Resume::Latest))?.0, cancellation()?)?
        }
        Some("--resume") if args.len() == 2 => interactive(
            connect(None, Some(&Resume::Id(args[1].clone())))?.0,
            cancellation()?,
        )?,
        _ => bail!("invalid arguments; see --help"),
    }
    Ok(())
}

enum Resume {
    Latest,
    Id(String),
}

struct AskOptions {
    prompt: String,
    json: bool,
    effort: Option<String>,
    resume: Option<Resume>,
}

impl AskOptions {
    fn parse(args: &[String]) -> Result<Self> {
        let mut json = false;
        let mut effort = None;
        let mut resume = None;
        let mut prompt = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--json" => json = true,
                "-c" | "--continue" => {
                    ensure!(resume.is_none(), "duplicate resume option");
                    resume = Some(Resume::Latest);
                }
                "--resume" => {
                    ensure!(resume.is_none(), "duplicate resume option");
                    resume = Some(Resume::Id(
                        args.next()
                            .context("--resume requires a Session ID")?
                            .clone(),
                    ));
                }
                "--effort" => {
                    effort = Some(args.next().context("--effort requires a value")?.clone())
                }
                "--" => {
                    prompt.extend(args);
                    break;
                }
                other if other.starts_with('-') && other != "-" => {
                    bail!("unknown ask option: {other}")
                }
                _ => prompt.push(arg),
            }
        }
        ensure!(!prompt.is_empty(), "ask requires a prompt");
        let prompt = if prompt.len() == 1 && prompt[0] == "-" {
            let mut input = String::new();
            io::stdin().read_to_string(&mut input)?;
            input
        } else {
            prompt
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        };
        Ok(Self {
            prompt,
            json,
            effort,
            resume,
        })
    }
}

fn cancellation() -> Result<Arc<AtomicBool>> {
    let cancel = Arc::new(AtomicBool::new(false));
    let signal = cancel.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
    Ok(cancel)
}

fn connect(
    effort: Option<&str>,
    resume: Option<&Resume>,
) -> Result<(Session<ChatCompletions>, String)> {
    let home = env::var_os("NIB_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .map(|home| std::path::PathBuf::from(home).join(".nib"))
        })
        .context("set NIB_HOME or HOME")?;
    let cwd = env::current_dir()?;
    let directory = home.join("sessions");
    let resumed = match resume {
        Some(Resume::Latest) => Some(session::log::Log::resume(
            &directory,
            &session::log::Log::latest(&directory, &cwd)?,
        )?),
        Some(Resume::Id(id)) => Some(session::log::Log::resume(&directory, id)?),
        None => None,
    };
    if let Some((log, _)) = &resumed {
        ensure!(
            log.header["provider"] == "chat_completions",
            "unsupported resumed provider"
        );
    }
    let base = env::var("NIB_BASE_URL")
        .context("set NIB_BASE_URL to an OpenAI-compatible Chat Completions base URL")?;
    let model = if let Some((log, _)) = &resumed {
        log.header["model"]
            .as_str()
            .context("missing Session model")?
            .to_owned()
    } else {
        env::var("NIB_MODEL").context("set NIB_MODEL")?
    };
    let key = env::var("NIB_API_KEY").ok().filter(|s| !s.is_empty());
    let effort = effort
        .map(str::to_owned)
        .or_else(|| {
            env::var("NIB_REASONING_EFFORT")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "default".into());
    let mut provider = ChatCompletions::new(&base, model.clone(), key)?;
    provider.set_effort(&effort)?;
    let mut limits = Limits::default();
    limits.idle = duration_env("NIB_STREAM_IDLE_TIMEOUT_S", limits.idle)?;
    limits.content = duration_env("NIB_STREAM_CONTENT_TIMEOUT_S", limits.content)?;
    limits.request = duration_env("NIB_REQUEST_TIMEOUT_S", limits.request)?;
    provider.set_limits(limits)?;
    let context_window = positive_env("NIB_CONTEXT_WINDOW")?.unwrap_or(128000);
    let max_steps = positive_env("NIB_MAX_STEPS")?
        .map(usize::try_from)
        .transpose()?;
    let session = Session::open(
        provider,
        session::Settings {
            home,
            cwd,
            model,
            effort: effort.clone(),
            context_window,
            max_steps,
            tune: env::var("NIB_TUNE").unwrap_or_default(),
        },
        resumed,
    )?;
    Ok((session, effort))
}

fn positive_env(name: &str) -> Result<Option<u64>> {
    let Some(value) = env::var_os(name) else {
        return Ok(None);
    };
    let value: u64 = value
        .to_str()
        .context("invalid limit")?
        .parse()
        .with_context(|| format!("invalid {name}"))?;
    ensure!(value > 0, "{name} must be positive");
    Ok(Some(value))
}

fn duration_env(name: &str, default: Duration) -> Result<Duration> {
    let Some(value) = env::var_os(name) else {
        return Ok(default);
    };
    let seconds: u64 = value
        .to_str()
        .context("invalid timeout")?
        .parse()
        .with_context(|| format!("invalid {name}"))?;
    ensure!(seconds > 0, "{name} must be positive");
    Ok(Duration::from_secs(seconds))
}

fn interactive(mut session: Session<ChatCompletions>, cancel: Arc<AtomicBool>) -> Result<()> {
    let stdin = io::stdin();
    let terminal = stdin.is_terminal() && io::stdout().is_terminal();
    let mut input = stdin.lock();
    let mut line = String::new();
    loop {
        if terminal {
            print!("nib > ");
            io::stdout().flush()?;
        }
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        cancel.store(false, Ordering::Release);
        match line.trim_end_matches(['\r', '\n']) {
            "/quit" => break,
            "/new" => session.reset()?,
            s if s.trim().is_empty() => {}
            s => match session.turn(s.into(), &cancel, &mut TurnStats::default(), |event| {
                if let SessionEvent::RunEnd { result, .. } = event {
                    show_run(result);
                }
            }) {
                Ok(answer) => println!("{}", terminal_text(&answer)),
                Err(error) => eprintln!("Error: {error:#}"),
            },
        }
    }
    Ok(())
}

fn emit(value: Value) {
    println!("{value}");
    let _ = io::stdout().flush();
}

fn json_event(event: SessionEvent<'_>, effort: &str) {
    match event {
        SessionEvent::Step(n) => emit(json!({"step": {"n": n, "effort": effort}})),
        SessionEvent::Stream(StreamEvent::Text(text)) => {
            emit(json!({"delta": {"kind": "text", "text": text}}))
        }
        SessionEvent::Stream(StreamEvent::Reasoning(text)) => {
            emit(json!({"delta": {"kind": "reasoning", "text": text}}))
        }
        SessionEvent::Stream(StreamEvent::Retry {
            attempt,
            delay_ms,
            reason,
        }) => emit(json!({"retry": {"attempt": attempt, "delay_ms": delay_ms, "reason": reason}})),
        SessionEvent::Stream(StreamEvent::AttemptStarted) => {}
        SessionEvent::Stream(StreamEvent::Data(bytes)) => debug_assert!(bytes > 0),
        SessionEvent::Stream(StreamEvent::AttemptFinished(report)) => {
            debug_assert!(report.end_ms >= report.start_ms);
        }
        SessionEvent::Stream(StreamEvent::ToolArguments { index, bytes }) => {
            // Argument progress is internal; it is not a text delta.
            debug_assert!(index <= 64 && bytes > 0);
        }
        SessionEvent::RunStart(code) => emit(json!({"run_start": code})),
        SessionEvent::RunEnd { result, output } => {
            emit(
                json!({"run_end": {"ok": result.ok, "output": output, "changes": [], "tool_summary": {"counts": [], "omitted": 0, "failures": 0, "files": []}}}),
            );
        }
        SessionEvent::Usage(usage) => emit(json!({"usage": usage})),
        SessionEvent::Notice(text) => emit(json!({"notice":text})),
    }
}

fn show_session_event(event: SessionEvent<'_>) {
    match event {
        SessionEvent::RunEnd { result, .. } => show_run(result),
        SessionEvent::Notice(text) => eprintln!("{text}"),
        _ => {}
    }
}

fn show_run(result: &sandbox::RunResult) {
    eprintln!("Run{}", if result.ok { "" } else { " failed" });
    if !result.logs.is_empty() {
        eprint!("{}", terminal_text(&result.logs));
    }
    if let Some(value) = &result.value {
        eprintln!("{}", terminal_text(value));
    }
    if let Some(error) = &result.error {
        eprintln!("{}", terminal_text(error));
    }
    if result.truncated {
        eprintln!("Run output truncated");
    }
}

fn terminal_text(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}
