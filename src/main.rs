mod cli;
mod provider;
use nib::sandbox;
mod session;
mod tui;

use anyhow::{Result, bail, ensure};
use nib::config::{self, Env};
use provider::{ChatCompletions, Limits, Protocol, StreamEvent, WireConfig};
use serde_json::{Value, json};
use session::{Session, SessionEvent, TurnStats};
use std::{
    env,
    io::{self, BufRead, IsTerminal, Write},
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
            eprintln!("nib: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn entry() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let json = cli::json_requested(&args);
    let command = match cli::parse(args) {
        Ok(command) => command,
        Err(error) => cli_failure(error, json),
    };
    match command {
        cli::Command::Version => println!("nib {}", cli::VERSION),
        cli::Command::Help => print!("{}", cli::HELP),
        cli::Command::Login(args) => {
            nib::auth::cli::login(&runtime_env()?, &args, cancellation()?.as_ref())?
        }
        cli::Command::Extensions(args) => nib::extensions::cli(&args)?,
        cli::Command::Replay(args) => nib::replay::cli(&args, &config::home(&runtime_env()?)?)?,
        cli::Command::ClearImages(id) => {
            let sessions = config::home(&runtime_env()?)?.join("sessions");
            let count = nib::image::clear_session(&sessions, &id)?;
            println!("Removed {count} stored images; Session history retained.");
        }
        cli::Command::Logout(args) => nib::auth::cli::logout(&runtime_env()?, &args)?,
        cli::Command::ConfigShow => {
            let cfg = effective_config(&runtime_env()?, None, None)?;
            println!(
                "{}",
                json!({"provider":cfg.provider,"protocol":cfg.protocol,"model":cfg.model,
                "context_window":cfg.context_window,"reasoning":cfg.reasoning,"limits":cfg.limits,
                "vision":cfg.vision,"custom_run":cfg.custom_run,"max_output":cfg.max_output,
                "can_disable_reasoning":cfg.can_disable_reasoning,"small_model":cfg.small_model,
                "credential":cfg.credential.source.description(),"stored":cfg.credential.stored})
            );
        }
        cli::Command::Js {
            code,
            record: record_mode,
        } => {
            let record = sandbox::run(&code, cancellation()?);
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
        cli::Command::Ask {
            options,
            json,
            prompt,
        } => {
            let prompt = match cli::read_prompt(prompt, json) {
                Ok(Some(prompt)) => prompt,
                Ok(None) => return Ok(()),
                Err(error) => cli_failure(error, json),
            };
            let cancel = cancellation()?;
            let connected = runtime_env()
                .and_then(|env| connect(&env, options.effort.as_deref(), options.resume.as_ref()));
            let (mut session, effort) = match connected {
                Ok(value) => value,
                Err(error) if json => {
                    emit(
                        json!({"error": {"message": error.to_string(), "usage": provider::Usage::default(), "steps": 0}}),
                    );
                    std::process::exit(1);
                }
                Err(error) => return Err(error),
            };
            if json {
                emit(json!({"start": {"session_id": session.id()}}));
            }
            let mut stats = TurnStats::default();
            let answer =
                session.turn_with_images(prompt, &options.images, &cancel, &mut stats, |event| {
                    if json {
                        json_event(event, &effort);
                    } else {
                        show_session_event(event);
                    }
                });
            match answer {
                Ok(answer) if json => emit(
                    json!({"end": {"text": answer, "usage": stats.usage, "steps": stats.steps, "timing":stats.timing}}),
                ),
                Ok(answer) => println!("{}", terminal_text(&answer)),
                Err(error) if json => {
                    emit(
                        json!({"error": {"message": format!("{error:#}"), "usage": stats.usage, "steps": stats.steps, "timing":stats.timing}}),
                    );
                    std::process::exit(1);
                }
                Err(error) => return Err(error),
            }
        }
        cli::Command::Interactive(options) => {
            start_interactive(options.effort.as_deref(), options.resume.as_ref())?
        }
    }
    Ok(())
}

use cli::Resume;

fn cli_failure(error: cli::Error, json: bool) -> ! {
    if json {
        emit(
            json!({"error": {"message": error.machine_message(), "usage": provider::Usage::default(), "steps": 0}}),
        );
    } else {
        eprintln!("nib: {}", error.message);
    }
    std::process::exit(1)
}

fn cancellation() -> Result<Arc<AtomicBool>> {
    let cancel = Arc::new(AtomicBool::new(false));
    let signal = cancel.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
    Ok(cancel)
}

// Resolve the development defaults only for commands that need a runtime home.
// No process-global environment changes, and help/version/js remain independent.
fn runtime_env() -> Result<Env> {
    config::development_env(env::vars().collect())
}

fn effective_config(
    env: &Env,
    effort: Option<&str>,
    session: Option<(&str, Option<&str>)>,
) -> Result<nib::config::Resolved> {
    use nib::{
        auth::{Lookup, Store},
        config::{Effort, FileConfig},
    };
    let effort = effort.map(Effort::parse).transpose()?;
    // Keep the original prototype's explicit endpoint-only invocation isolated
    // from ambient credential files until the full CLI is integrated.
    if session.is_none_or(|(provider, _)| provider == "chat_completions")
        && !env.contains_key("NIB_PROVIDER")
        && env.get("NIB_BASE_URL").is_some_and(|v| !v.is_empty())
        && env.get("NIB_MODEL").is_some_and(|v| !v.is_empty())
        && env
            .get("NIB_HOME")
            .is_none_or(|h| !std::path::Path::new(h).join("config.toml").exists())
    {
        let mut env = env.clone();
        env.insert("NIB_PROVIDER".into(), "chat_completions".into());
        let store = Store::default();
        let file = FileConfig::default();
        let lookup = Lookup {
            env: &env,
            nib: &store,
            codex: &store,
        };
        let current = file.resolve(&env, &lookup, effort)?;
        return if let Some((provider, model)) = session
            && model.is_some_and(|m| m != current.model)
        {
            file.resume(&env, &lookup, &current, provider, model, effort)
        } else {
            Ok(current)
        };
    }
    config::load_session(env, &config::home(env)?, effort, session)
}

fn connect(
    env: &Env,
    effort: Option<&str>,
    resume: Option<&Resume>,
) -> Result<(Session<ChatCompletions>, String)> {
    let home = config::home(env)?;
    let cwd = env::current_dir()?;
    let directory = home.join("sessions");
    let mut resumed = match resume {
        Some(Resume::Latest) => Some(session::log::Log::resume(
            &directory,
            &session::log::Log::latest(&directory, &cwd)?,
        )?),
        Some(Resume::Id(id)) => Some(session::log::Log::resume(&directory, id)?),
        None => None,
    };
    let persisted = resumed.as_ref().map(|(log, _)| {
        let provider = log.header["custom_provider"]
            .as_str()
            .or_else(|| log.header["provider"].as_str())
            .unwrap_or("chat_completions");
        (provider, log.header["model"].as_str())
    });
    let cfg = effective_config(env, effort, persisted)?;
    if let Some((log, _)) = &mut resumed {
        // Session settings and future commits must label the resolved identity.
        log.header["provider"] = json!(cfg.provider);
        log.header["model"] = json!(cfg.model);
    }
    let (provider, settings) = prepare_provider(cfg, env)?;
    let effort = settings.effort.clone();
    let session = Session::open(provider, settings, resumed)?;
    Ok((session, effort))
}

fn prepare_provider(
    cfg: config::Resolved,
    env: &Env,
) -> Result<(ChatCompletions, session::Settings)> {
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
        vision: cfg.vision,
        account_id: cfg.credential.tokens.as_ref().map(|t| t.account_id.clone()),
        cache_key: String::new(), // Bound to the durable Session on open.
        reasoning_summary: matches!(cfg.reasoning_summary, nib::config::Summary::Auto),
        fast: cfg.codex_fast,
        codex_websocket: matches!(cfg.codex_transport, nib::config::CodexTransport::Websocket),
        max_output: cfg.max_output,
        key_hint: cfg.key_hint().to_owned(),
    };
    let mut provider = ChatCompletions::resolved(&cfg.base_url, cfg.model.clone(), key, wire)?;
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
    Ok((
        provider,
        session::Settings {
            home: config::home(env)?,
            cwd: env::current_dir()?,
            model: cfg.model,
            provider: cfg.provider,
            effort,
            context_window: cfg.context_window,
            max_steps: cfg.limits.max_steps.map(usize::try_from).transpose()?,
            tune: env.get("NIB_TUNE").cloned().unwrap_or_default(),
            record_tools: cfg.record_tools,
            run_output_bytes: usize::try_from(cfg.limits.run_output_bytes)?,
        },
    ))
}

fn start_interactive(effort: Option<&str>, resume: Option<&Resume>) -> Result<()> {
    let env = runtime_env()?;
    let effort_override = effort.map(str::to_owned);
    let (session, effort) = connect(&env, effort, resume)?;
    let cancel = cancellation()?;
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        interactive_tui(session, effort, cancel, env, effort_override)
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
    runtime_env: Env,
    effort_override: Option<String>,
) -> Result<()> {
    use std::sync::mpsc;
    let (commands, work) = mpsc::channel();
    let (events, receive) = mpsc::channel();
    let root = env::current_dir()?;
    let home = config::home(&runtime_env)?;
    let label = format!("{}/{} · {}", session.provider_id(), session.model(), effort);
    let history = tui::History::load(
        &home
            .join("sessions")
            .join(format!("{}.jsonl", session.id())),
    )?;
    let worker_cancel = cancel.clone();
    let worker = std::thread::spawn(move || {
        for command in work {
            match command {
                tui::Command::Submit { prompt, turn } => {
                    // The generation tags future asynchronous prediction replies.
                    debug_assert!(turn > 0);
                    let forward = |event: SessionEvent<'_>| {
                        if let Some(event) = tui::Event::from_session(event) {
                            let _ = events.send(event);
                        }
                    };
                    let result = if let Some(focus) = compact_focus(&prompt) {
                        session
                            .compact_manual(focus, &worker_cancel, forward)
                            .map(|()| String::new())
                    } else {
                        session.turn(prompt, &worker_cancel, &mut TurnStats::default(), forward)
                    };
                    if events
                        .send(tui::Event::End(result.map_err(|e| format!("{e:#}"))))
                        .is_err()
                    {
                        break;
                    }
                }
                tui::Command::SelectModel { provider, model } => {
                    let result = (|| -> Result<String> {
                        ensure!(
                            provider == session.provider_id(),
                            "Switching services requires a new Session (not implemented here)"
                        );
                        let cfg = effective_config(
                            &runtime_env,
                            effort_override.as_deref(),
                            Some((&provider, Some(&model))),
                        )?;
                        ensure!(
                            cfg.provider == provider && cfg.model == model,
                            "Selected model did not resolve"
                        );
                        let (replacement, settings) = prepare_provider(cfg, &runtime_env)?;
                        let label = format!(
                            "{}/{} · {}",
                            settings.provider, settings.model, settings.effort
                        );
                        session.switch_model(replacement, settings)?;
                        Ok(label)
                    })();
                    if events
                        .send(tui::Event::ModelSelected(
                            result.map_err(|e| format!("{e:#}")),
                        ))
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
        history,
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

fn compact_focus(prompt: &str) -> Option<&str> {
    let rest = prompt.trim().strip_prefix("/compact")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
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
            s if compact_focus(s).is_some() => {
                if let Err(error) =
                    session.compact_manual(compact_focus(s).unwrap(), &cancel, |event| {
                        if let SessionEvent::Notice(text) = event {
                            eprintln!("{}", terminal_text(text));
                        }
                    })
                {
                    eprintln!("Error: {error:#}");
                }
            }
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
