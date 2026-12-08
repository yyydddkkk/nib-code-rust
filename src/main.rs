mod provider;
mod sandbox;
mod session;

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
            "nib-rust\n\nUsage: nib [ask [--json] [--effort <level>] <prompt> | js <code> | --version]\n\nProvider: NIB_BASE_URL, NIB_MODEL, NIB_API_KEY"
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
            let connected = connect(options.effort.as_deref());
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
                // Prototype identifier; persistence and resume are owned by session-log.
                let id = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
                    ^ u128::from(std::process::id());
                emit(json!({"start": {"session_id": format!("{id:032x}")}}));
            }
            let mut stats = TurnStats::default();
            let answer = session.turn(options.prompt, &cancel, &mut stats, |event| {
                if options.json {
                    json_event(event, &effort);
                } else if let SessionEvent::RunEnd(result) = event {
                    show_run(result);
                }
            });
            match answer {
                Ok(answer) if options.json => emit(
                    json!({"end": {"text": answer, "usage": stats.usage, "steps": stats.steps}}),
                ),
                Ok(answer) => println!("{}", terminal_text(&answer)),
                Err(error) if options.json => {
                    emit(
                        json!({"error": {"message": format!("{error:#}"), "usage": stats.usage, "steps": stats.steps}}),
                    );
                    std::process::exit(1);
                }
                Err(error) => return Err(error),
            }
        }
        None => interactive(connect(None)?.0, cancellation()?)?,
        _ => bail!("invalid arguments; see --help"),
    }
    Ok(())
}

struct AskOptions {
    prompt: String,
    json: bool,
    effort: Option<String>,
}

impl AskOptions {
    fn parse(args: &[String]) -> Result<Self> {
        let mut json = false;
        let mut effort = None;
        let mut prompt = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--json" => json = true,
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
        })
    }
}

fn cancellation() -> Result<Arc<AtomicBool>> {
    let cancel = Arc::new(AtomicBool::new(false));
    let signal = cancel.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
    Ok(cancel)
}

fn connect(effort: Option<&str>) -> Result<(Session<ChatCompletions>, String)> {
    let base = env::var("NIB_BASE_URL")
        .context("set NIB_BASE_URL to an OpenAI-compatible Chat Completions base URL")?;
    let model = env::var("NIB_MODEL").context("set NIB_MODEL")?;
    let key = env::var("NIB_API_KEY").ok().filter(|s| !s.is_empty());
    let effort = effort
        .map(str::to_owned)
        .or_else(|| {
            env::var("NIB_REASONING_EFFORT")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "default".into());
    // Explicit test/CLI adapter; service discovery and credential precedence
    // belong to config-auth.
    let service = env::var("NIB_PROVIDER").unwrap_or_else(|_| "chat_completions".into());
    let protocol = match env::var("NIB_PROTOCOL").ok().as_deref() {
        Some("responses") => Protocol::Responses,
        Some("anthropic_messages") => Protocol::AnthropicMessages,
        Some("chat_completions") => Protocol::ChatCompletions,
        Some(_) => bail!("unknown provider protocol"),
        None => match service.as_str() {
            "openai" | "codex" | "xai" => Protocol::Responses,
            "anthropic" => Protocol::AnthropicMessages,
            _ => Protocol::ChatCompletions,
        },
    };
    let mut provider = if service == "chat_completions" && protocol == Protocol::ChatCompletions {
        ChatCompletions::new(&base, model, key)?
    } else {
        let wire = WireConfig {
            protocol,
            custom_run: matches!(service.as_str(), "openai" | "codex")
                && env::var("NIB_CODEX_RUN_TOOL").as_deref() != Ok("function"),
            codex_websocket: env::var("NIB_CODEX_TRANSPORT").as_deref() != Ok("sse"),
            fast: env::var("NIB_CODEX_FAST").as_deref() == Ok("true"),
            account_id: env::var("NIB_CODEX_ACCOUNT_ID").ok(),
            reasoning_summary: env::var("NIB_REASONING_SUMMARY").as_deref() == Ok("auto"),
            cache_key: format!(
                "rust-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
            ),
            provider: service,
            ..WireConfig::default()
        };
        ChatCompletions::resolved(&base, model, key, wire)?
    };
    provider.set_effort(&effort)?;
    let mut limits = Limits::default();
    limits.idle = duration_env("NIB_STREAM_IDLE_TIMEOUT_S", limits.idle)?;
    limits.content = duration_env("NIB_STREAM_CONTENT_TIMEOUT_S", limits.content)?;
    limits.request = duration_env("NIB_REQUEST_TIMEOUT_S", limits.request)?;
    provider.set_limits(limits)?;
    Ok((Session::new(provider), effort))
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
            "/new" => session.reset(),
            s if s.trim().is_empty() => {}
            s => match session.turn(s.into(), &cancel, &mut TurnStats::default(), |event| {
                if let SessionEvent::RunEnd(result) = event {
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
        SessionEvent::RunEnd(result) => {
            let mut output = result.logs.clone();
            if let Some(value) = &result.value {
                output.push_str("result: ");
                output.push_str(value);
            }
            if let Some(error) = &result.error {
                output.push_str(error);
            }
            emit(
                json!({"run_end": {"ok": result.ok, "output": output, "changes": [], "tool_summary": {"counts": [], "omitted": 0, "files": []}}}),
            );
        }
        SessionEvent::Usage(usage) => emit(json!({"usage": usage})),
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
