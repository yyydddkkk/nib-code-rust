mod provider;
mod sandbox;
mod session;
mod tui;

use anyhow::{Context, Result, bail, ensure};
use provider::{ChatCompletions, Limits, Protocol, StreamEvent, WireConfig};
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
    time::{Duration, SystemTime, UNIX_EPOCH},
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
            "nib-rust\n\nUsage: nib [ask [--json] [--effort <level>] [-c | --resume <id>] <prompt> | -c | --resume <id> | js [--record] <code> | --version]\n\nnib login [service] [--device]\nnib logout <service>\nnib config show\n\nProvider: NIB_BASE_URL, NIB_MODEL, NIB_API_KEY"
        ),
        Some("extensions") => nib::extensions::cli(&args[1..])?,
        Some("replay") => nib::replay::cli(&args[1..])?,
        Some("login") => {
            nib::auth::cli::login(&env::vars().collect(), &args[1..], cancellation()?.as_ref())?
        }
        Some("logout") => nib::auth::cli::logout(&env::vars().collect(), &args[1..])?,
        Some("config") if args.get(1).map(String::as_str) == Some("show") && args.len() == 2 => {
            let cfg = effective_config(None)?;
            println!(
                "{}",
                json!({"provider":cfg.provider,"protocol":cfg.protocol,"model":cfg.model,
                "context_window":cfg.context_window,"reasoning":cfg.reasoning,"limits":cfg.limits,
                "vision":cfg.vision,"custom_run":cfg.custom_run,"max_output":cfg.max_output,
                "can_disable_reasoning":cfg.can_disable_reasoning,"small_model":cfg.small_model,
                "credential":cfg.credential.source.description(),"stored":cfg.credential.stored})
            );
        }
        Some("js") if args.len() >= 2 => {
            let record_mode = args[1] == "--record" && args.len() >= 3;
            let record = sandbox::run(
                &args[if record_mode { 2 } else { 1 }..].join(" "),
                cancellation()?,
            );
            let result = record.preview();
            if record_mode {
                println!("{}", serde_json::to_string(&record)?);
            } else {
                println!("{}", serde_json::to_string(&result)?);
            }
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
        None => start_interactive(None)?,
        Some("-c" | "--continue") if args.len() == 1 => start_interactive(Some(&Resume::Latest))?,
        Some("--resume") if args.len() == 2 => {
            start_interactive(Some(&Resume::Id(args[1].clone())))?
        }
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

fn effective_config(effort: Option<&str>) -> Result<nib::config::Resolved> {
    use nib::{
        auth::{Lookup, Store},
        config::{self, Effort, Env, FileConfig},
    };
    let mut env: Env = env::vars().collect();
    let effort = effort.map(Effort::parse).transpose()?;
    // Keep the original prototype's explicit endpoint-only invocation isolated
    // from ambient credential files until the full CLI is integrated.
    if !env.contains_key("NIB_PROVIDER")
        && env.get("NIB_BASE_URL").is_some_and(|v| !v.is_empty())
        && env.get("NIB_MODEL").is_some_and(|v| !v.is_empty())
        && env
            .get("NIB_HOME")
            .is_none_or(|h| !std::path::Path::new(h).join("config.toml").exists())
    {
        env.insert("NIB_PROVIDER".into(), "chat_completions".into());
        let store = Store::default();
        return FileConfig::default().resolve(
            &env,
            &Lookup {
                env: &env,
                nib: &store,
                codex: &store,
            },
            effort,
        );
    }
    config::load(&env, &config::home(&env)?, effort)
}

fn connect(
    effort: Option<&str>,
    resume: Option<&Resume>,
) -> Result<(Session<ChatCompletions>, String)> {
    let home = nib::config::home(&env::vars().collect())?;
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
    let mut cfg = effective_config(effort)?;
    if let Some((log, _)) = &resumed {
        ensure!(
            log.header["provider"] == cfg.provider,
            "resumed provider differs from selected provider"
        );
        cfg.model = log.header["model"]
            .as_str()
            .context("missing Session model")?
            .to_owned();
    }
    let model = cfg.model.clone();
    ensure!(
        cfg.credential.source.available() || cfg.provider == "chat_completions",
        "No provider · run nib login"
    );
    let effort = cfg.reasoning.chat_effort().to_owned();
    let protocol = match cfg.protocol {
        nib::config::Protocol::ChatCompletions => Protocol::ChatCompletions,
        nib::config::Protocol::Responses => Protocol::Responses,
        nib::config::Protocol::AnthropicMessages => Protocol::AnthropicMessages,
    };
    let key = cfg
        .credential
        .tokens
        .as_ref()
        .map(|t| t.access_token.clone())
        .or_else(|| cfg.credential.api_key().map(str::to_owned));
    let wire = WireConfig {
        provider: cfg.provider.clone(),
        protocol,
        custom_run: cfg.custom_run,
        account_id: cfg.credential.tokens.as_ref().map(|t| t.account_id.clone()),
        cache_key: format!(
            "rust-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ),
        reasoning_summary: matches!(cfg.reasoning_summary, nib::config::Summary::Auto),
        fast: cfg.codex_fast,
        codex_websocket: matches!(cfg.codex_transport, nib::config::CodexTransport::Websocket),
        max_output: cfg.max_output,
        key_hint: cfg.key_hint().to_owned(),
    };
    let mut provider = ChatCompletions::resolved(&cfg.base_url, cfg.model, key, wire)?;
    // The streaming checkpoint treats an implicit effort on the legacy
    // Chat Completions identity as enabled thinking. Keep that wire contract;
    // the independent resolved configuration retains the original tri-state.
    let thinking = cfg.reasoning.thinking.or_else(|| {
        (cfg.provider == "chat_completions" && cfg.reasoning.effort.is_some()).then_some(true)
    });
    provider.configure_reasoning(
        thinking,
        if thinking == Some(false) {
            Some("off")
        } else {
            cfg.reasoning.effort.map(|e| e.as_str())
        },
        matches!(cfg.provider.as_str(), "deepseek" | "chat_completions"),
    )?;
    provider.set_limits(Limits {
        idle: Duration::from_secs(cfg.limits.stream_idle_timeout_s),
        content: Duration::from_secs(cfg.limits.stream_content_timeout_s),
        request: Duration::from_secs(cfg.limits.request_timeout_s),
    })?;
    let session = Session::open(
        provider,
        session::Settings {
            home,
            cwd,
            model,
            provider: cfg.provider,
            effort: effort.clone(),
            context_window: cfg.context_window,
            max_steps: cfg.limits.max_steps.map(usize::try_from).transpose()?,
            tune: env::var("NIB_TUNE").unwrap_or_default(),
        },
        resumed,
    )?;
    Ok((session, effort))
}

fn start_interactive(resume: Option<&Resume>) -> Result<()> {
    let (session, effort) = connect(None, resume)?;
    let cancel = cancellation()?;
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        interactive_tui(session, effort, cancel)
    } else {
        interactive(session, cancel)
    }
}

// Thin adapter: Session runs on its own thread; the TUI only consumes events
// and emits commands. Cancellation must not wait behind a blocking Turn.
fn interactive_tui(
    mut session: Session<ChatCompletions>,
    effort: String,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    use std::sync::mpsc;
    let (commands, work) = mpsc::channel();
    let (events, receive) = mpsc::channel();
    let root = env::current_dir()?;
    let label = format!("{} · {}", session.model(), effort);
    let worker_cancel = cancel.clone();
    let worker = std::thread::spawn(move || {
        for command in work {
            match command {
                tui::Command::Submit { prompt, turn } => {
                    // The generation tags future asynchronous prediction replies.
                    debug_assert!(turn > 0);
                    let result =
                        session.turn(prompt, &worker_cancel, &mut TurnStats::default(), |event| {
                            if let Some(event) = tui::Event::from_session(event) {
                                let _ = events.send(event);
                            }
                        });
                    if events
                        .send(tui::Event::End(result.map_err(|e| format!("{e:#}"))))
                        .is_err()
                    {
                        break;
                    }
                }
                tui::Command::Reset => {
                    if let Err(error) = session.reset() {
                        let _ = events.send(tui::Event::End(Err(error.to_string())));
                    }
                }
                tui::Command::Quit => break,
                tui::Command::Cancel => {}
            }
        }
    });
    let result = tui::run(
        root,
        vec![],
        label,
        |command| match command {
            tui::Command::Cancel => cancel.store(true, Ordering::Release),
            tui::Command::Submit { .. } => {
                cancel.store(false, Ordering::Release);
                let _ = commands.send(command);
            }
            _ => {
                let _ = commands.send(command);
            }
        },
        receive,
    );
    cancel.store(true, Ordering::Release);
    drop(commands);
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("Session worker panicked"))?;
    result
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
            debug_assert!(index <= 256 && bytes > 0);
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
