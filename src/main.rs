mod cli;
mod file_cli;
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
        cli::Command::Help => {
            print!("{}", cli::HELP);
            let provider = help_provider();
            println!(
                "Active provider: {}",
                provider
                    .as_deref()
                    .unwrap_or("unavailable (invalid configuration)")
            );
        }
        cli::Command::Login(args) => {
            nib::auth::cli::login(&runtime_env()?, &args, cancellation()?.as_ref())?
        }
        cli::Command::Extensions(args) => nib::extensions::cli(&args)?,
        cli::Command::Files(args) => file_cli::run(&args)?,
        cli::Command::Lite { selection, live } => cli::lite::run(selection, live)?,
        cli::Command::Replay(args) => nib::replay::cli(&args, &config::home(&runtime_env()?)?)?,
        cli::Command::ForkSession(id) => {
            let sessions = config::home(&runtime_env()?)?.join("sessions");
            println!("{}", session::log::Log::fork(&sessions, &id)?);
        }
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
            let interactive_ask = prompt.is_none() && !json && io::stdin().is_terminal();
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
            let status = interactive_ask
                .then(cli::status::AskStatus::start)
                .flatten();
            let mut stats = TurnStats::default();
            let answer =
                session.turn_with_images(prompt, &options.images, &cancel, &mut stats, |event| {
                    if json {
                        json_event(event, &effort);
                    } else if let Some(status) = &status {
                        status.event(event);
                    } else if !interactive_ask {
                        show_session_event(event);
                    }
                });
            // Join the status worker and clear its line before final output or errors.
            drop(status);
            match answer {
                Ok(answer) if json => emit(
                    json!({"end": {"text": answer, "usage": stats.usage, "steps": stats.steps, "timing":stats.timing}}),
                ),
                Ok(answer) if interactive_ask => {
                    let text = terminal_text(&answer);
                    print!("{text}");
                    if !text.is_empty() && !text.ends_with('\n') {
                        println!();
                    }
                    io::stdout().flush()?;
                }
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
    #[cfg(unix)]
    {
        let signal = cancel.clone();
        // Signal callback performs only lock-free atomic stores, in this
        // order so the committed interruption marker identifies SIGTERM.
        unsafe {
            signal_hook::low_level::register(signal_hook::consts::SIGTERM, move || {
                PROCESS_TERMINATED.store(true, Ordering::Release);
                signal.store(true, Ordering::Release);
            })?;
        }
    }
    Ok(cancel)
}

static PROCESS_TERMINATED: AtomicBool = AtomicBool::new(false);
pub(crate) fn process_terminated() -> bool {
    PROCESS_TERMINATED.load(Ordering::Acquire)
}

// Help reads only provider selection and home paths, never credential variables or stores.
fn help_provider() -> Result<String> {
    let mut env = Env::new();
    for key in ["NIB_HOME", "HOME", "USERPROFILE", "NIB_PROVIDER"] {
        if let Some(value) = env::var_os(key) {
            env.insert(
                key.into(),
                value
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("Invalid {key}"))?,
            );
        }
    }
    let env = config::development_env(env)?;
    let file = config::FileConfig::load(&config::home(&env)?)?;
    Ok(file.provider_name(&env)?.to_owned())
}

// Resolve the development defaults only for commands that need a runtime home.
// No process-global environment changes, and help/version/js remain independent.
fn runtime_env() -> Result<Env> {
    let raw: Env = env::vars().collect();
    let explicit_codex_home = raw.contains_key("CODEX_HOME");
    let mut resolved = config::development_env(raw)?;
    // Only a saved, explicit opt-in enables the Codex CLI fallback. Merely
    // opening a fresh Rust installation never probes the live Codex store.
    if !explicit_codex_home
        && config::FileConfig::load(&config::home(&resolved)?)
            .is_ok_and(|file| file.reuse_codex_cli)
    {
        let home = config::default_codex_home(&resolved)?;
        resolved.insert(
            "CODEX_HOME".into(),
            home.into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid Codex home path"))?,
        );
    }
    Ok(resolved)
}

fn effective_config(
    env: &Env,
    effort: Option<&str>,
    session: Option<(&str, Option<&str>)>,
) -> Result<nib::config::Resolved> {
    if session.is_none()
        && let Some(spec) = env.get("NIB_TUNE")
    {
        session::validate_tuning(spec)?;
    }
    use nib::{
        auth::{Lookup, Store},
        config::{Effort, FileConfig},
    };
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
        let mut env = env.clone();
        env.insert("NIB_PROVIDER".into(), "chat_completions".into());
        if let Some((provider, _)) = session
            && provider != "chat_completions"
        {
            // The implicit endpoint belongs to Chat, not the selected service.
            return config::load_session(&env, &config::home(&env)?, effort, session);
        }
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
        let provider = session::log::service_identity(&log.header).unwrap_or("chat_completions");
        (provider, log.header["model"].as_str())
    });
    let selected_effort = resumed
        .as_ref()
        .and_then(|(log, _)| log.header["selected_effort"].as_str().map(str::to_owned));
    // Explicit startup overrides still win over a saved Session preference.
    let effective_effort = effort.or_else(|| {
        (!env.contains_key("NIB_THINKING") && !env.contains_key("NIB_REASONING_EFFORT"))
            .then_some(selected_effort.as_deref())
            .flatten()
    });
    let cfg = effective_config(env, effective_effort, persisted)?;
    if let Some((log, _)) = &mut resumed {
        // Session settings and future commits must label the resolved identity.
        session::log::set_provider_identity(&mut log.header, &cfg.provider);
        log.header["model"] = json!(cfg.model);
    }
    let (provider, mut settings) = prepare_provider(cfg, env)?;
    settings.selected_effort = selected_effort;
    let effort = settings.effort.clone();
    let session = Session::open(provider, settings, resumed)?;
    Ok((session, effort))
}

#[derive(Debug)]
struct NoProvider {
    codex: bool,
}
impl std::fmt::Display for NoProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.codex {
            return f.write_str("Codex credentials unavailable; run nib login codex");
        }
        let rust_alias = env::args_os().next().is_some_and(|path| {
            std::path::Path::new(&path)
                .file_name()
                .is_some_and(|name| name == "nib-rust")
        });
        write!(
            f,
            "No provider · run {} login",
            if rust_alias { "nib-rust" } else { "nib" }
        )
    }
}
impl std::error::Error for NoProvider {}

fn prepare_provider(
    cfg: config::Resolved,
    env: &Env,
) -> Result<(ChatCompletions, session::Settings)> {
    let keyless_chat = cfg.provider == "chat_completions"
        && cfg
            .base_url
            .parse::<http::Uri>()
            .is_ok_and(|uri| matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]")));
    if !cfg.credential.source.available() && !keyless_chat {
        return Err(NoProvider {
            codex: cfg.provider == "codex" && env.get("NIB_PROVIDER").is_some_and(|p| p == "codex"),
        }
        .into());
    }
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
        allow_keyless: cfg.credential.source == nib::auth::Source::NoKey,
    };
    let mut provider = ChatCompletions::resolved(&cfg.base_url, cfg.model.clone(), key, wire)?;
    if cfg.provider == "codex"
        && let Some(tokens) = cfg.credential.tokens.clone()
    {
        provider.configure_codex_login(
            env.get("NIB_AUTH_ISSUER")
                .map(String::as_str)
                .unwrap_or(nib::auth::oauth::DEFAULT_ISSUER),
            config::home(env)?,
            config::codex_home(env)?,
            tokens,
        )?;
    }
    let thinking = cfg.reasoning.thinking;
    provider.configure_reasoning(
        thinking,
        if thinking == Some(false) {
            Some("off")
        } else {
            cfg.reasoning.effort.map(|e| e.as_str())
        },
        matches!(cfg.provider.as_str(), "deepseek" | "chat_completions"),
    )?;
    let effort = provider.logged_effort().to_owned();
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
            selected_effort: None,
            context_window: cfg.context_window,
            max_steps: cfg.limits.max_steps.map(usize::try_from).transpose()?,
            tune: env.get("NIB_TUNE").cloned().unwrap_or_default(),
            patches_off: env.get("NIB_PATCHES_OFF").cloned().unwrap_or_default(),
            record_tools: cfg.record_tools,
            background_after_ms: match env.get("NIB_BACKGROUND_RUNS").map(String::as_str) {
                Some("on") => Some(cfg.limits.run_background_after_ms),
                None | Some("off") => None,
                _ => bail!("NIB_BACKGROUND_RUNS must be on or off"),
            },
            network: session::Network {
                mcp_http: env.get("NIB_MCP_HTTP").cloned(),
                search: match env.get("NIB_WEB_SEARCH").map(String::as_str) {
                    Some("on") => true,
                    None | Some("off") => false,
                    _ => bail!("NIB_WEB_SEARCH must be on or off"),
                },
            },
            fetch: env
                .get("NIB_FETCH_ORIGIN")
                .map(|origin| nib::tools::web::FetchOrigin::parse(origin))
                .transpose()?,
            run_output_bytes: usize::try_from(cfg.limits.run_output_bytes)?,
            sandbox: cfg.sandbox,
            hooks: cfg.hooks,
            user_home: env
                .get("HOME")
                .or_else(|| env.get("USERPROFILE"))
                .map(std::path::PathBuf::from),
            codex_home: config::codex_home(env).ok(),
            local_rust_toolchain: env
                .get("NIB_LOCAL_RUST_TOOLCHAIN")
                .map(std::path::PathBuf::from),
            agent_concurrency: usize::try_from(cfg.limits.agent_concurrency)?,
            query_limits: nib::background::QueryLimits {
                concurrency: usize::try_from(cfg.limits.llm_concurrency)?,
                calls: usize::try_from(cfg.limits.llm_calls_per_run)?,
                input_bytes: usize::try_from(cfg.limits.llm_input_kib * 1024)?,
            },
            query_small_model: cfg.small_model.map(str::to_owned),
        },
    ))
}

fn start_interactive(effort: Option<&str>, resume: Option<&Resume>) -> Result<()> {
    let mut env = runtime_env()?;
    let effort_override = effort.map(str::to_owned);
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    let cancel = cancellation()?;
    let (session, effort) = match connect(&env, effort, resume) {
        Ok(connected) => connected,
        Err(error) if terminal && resume.is_none() && error.is::<NoProvider>() => {
            if !nib::auth::cli::first_run(&env, &cancel, env::var_os("CODEX_HOME").is_none())? {
                return Ok(());
            }
            // Apply the user's saved Codex CLI opt-in or newly stored API key.
            env = runtime_env()?;
            connect(&env, effort, resume)?
        }
        Err(error) => return Err(error),
    };
    if terminal {
        interactive_tui(session, effort, cancel, env, effort_override)
    } else {
        interactive(session, cancel, env, effort_override)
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
    let worker_root = root.clone();
    // Publish an owned snapshot before the first Submit can block the Session.
    let publish_side = |session: &Session<ChatCompletions>, events: &mpsc::Sender<tui::Event>| {
        let _ = events.send(tui::Event::SideFactory(Arc::new(
            session.provider().side_factory(),
        )));
    };
    publish_side(&session, &events);
    let worker = std::thread::spawn(move || {
        for command in work {
            match command {
                tui::Command::Submit {
                    prompt,
                    images,
                    turn,
                } => {
                    // The generation tags future asynchronous prediction replies.
                    debug_assert!(turn > 0);
                    let forward = |event: SessionEvent<'_>| {
                        if let Some(event) = tui::Event::from_session(event) {
                            let _ = events.send(event);
                        }
                    };
                    let result = if let Some(focus) = compact_focus(&prompt) {
                        // The editor may expand a collapsed paste into a command.
                        // Do not silently drop selected attachments on that path.
                        if images.is_empty() {
                            session
                                .compact_manual(focus, &worker_cancel, forward)
                                .map(|()| String::new())
                        } else {
                            Err(anyhow::anyhow!("Compaction accepts text only"))
                        }
                    } else {
                        let input = session.turn_input();
                        if events.send(tui::Event::InputReady(input.clone())).is_err() {
                            break;
                        }
                        let answer = session.turn_with_images(
                            prompt,
                            &images,
                            &worker_cancel,
                            &mut TurnStats::default(),
                            forward,
                        );
                        input.close();
                        answer
                    };
                    publish_side(&session, &events);
                    if events
                        .send(tui::Event::End(result.map_err(|e| format!("{e:#}"))))
                        .is_err()
                    {
                        break;
                    }
                }
                command
                @ (tui::Command::SelectModel { .. } | tui::Command::SelectEffort { .. }) => {
                    let result = match command {
                        tui::Command::SelectModel { provider, model } => select_model(
                            &mut session,
                            &runtime_env,
                            effort_override.as_deref(),
                            &provider,
                            &model,
                            None,
                        ),
                        tui::Command::SelectEffort { effort } => {
                            let provider = session.provider_id().to_owned();
                            let model = session.model().to_owned();
                            select_model(
                                &mut session,
                                &runtime_env,
                                effort_override.as_deref(),
                                &provider,
                                &model,
                                Some(&effort),
                            )
                        }
                        _ => unreachable!(),
                    };
                    publish_side(&session, &events);
                    if events
                        .send(tui::Event::ModelSelected(
                            result.map_err(|e| format!("{e:#}")),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
                tui::Command::Status => {
                    if events
                        .send(tui::Event::Status(session.status_lines()))
                        .is_err()
                    {
                        break;
                    }
                }
                tui::Command::ListSessions => {
                    let result = session::log::Log::list(&home.join("sessions"), &worker_root)
                        .map_err(|error| format!("{error:#}"));
                    if events.send(tui::Event::SessionsListed(result)).is_err() {
                        break;
                    }
                }
                tui::Command::Resume(id) => {
                    let result =
                        resume_session(&mut session, &runtime_env, effort_override.as_deref(), &id)
                            .map_err(|error| format!("{error:#}"));
                    publish_side(&session, &events);
                    if events.send(tui::Event::SessionSelected(result)).is_err() {
                        break;
                    }
                }
                tui::Command::Reset => {
                    let result = session
                        .reset()
                        .map(|()| {
                            Some(tui::SessionSelection {
                                id: session.id().into(),
                                label: session_label(&session),
                                history: tui::History::default(),
                                resumed: false,
                            })
                        })
                        .map_err(|error| format!("{error:#}"));
                    publish_side(&session, &events);
                    if events.send(tui::Event::SessionSelected(result)).is_err() {
                        break;
                    }
                }
                tui::Command::Undo => {
                    worker_cancel.store(false, Ordering::Release);
                    let text = session
                        .undo(&worker_cancel)
                        .unwrap_or_else(|error| format!("Undo failed: {error:#}"));
                    if events.send(tui::Event::UndoResult(text)).is_err() {
                        break;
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

fn session_label(session: &Session<ChatCompletions>) -> String {
    format!(
        "{}/{} · {}",
        session.provider_id(),
        session.model(),
        session.effort()
    )
}

// Only swap after the new Session is locked, resolved and its presentation
// history is available. Retain the old Session (including its provider) on
// any failure; a same-ID request never attempts to acquire its own lock.
fn resume_session(
    current: &mut Session<ChatCompletions>,
    env: &Env,
    effort: Option<&str>,
    prefix: &str,
) -> Result<Option<tui::SessionSelection>> {
    let directory = config::home(env)?.join("sessions");
    let id = session::log::Log::resolve_id(&directory, &env::current_dir()?, prefix)?;
    if id == current.id() {
        return Ok(None);
    }
    let (next, _) = connect(env, effort, Some(&Resume::Id(id.clone())))?;
    let history = tui::History::load(&directory.join(format!("{id}.jsonl")))?;
    let label = session_label(&next);
    *current = next;
    Ok(Some(tui::SessionSelection {
        id,
        label,
        history,
        resumed: true,
    }))
}

// Only interactive, user-originated commands reach this function. Resolve
// and construct the complete replacement before touching the Session log.
fn select_model(
    session: &mut Session<ChatCompletions>,
    env: &Env,
    startup_effort: Option<&str>,
    provider: &str,
    model: &str,
    effort: Option<&str>,
) -> Result<tui::ModelSelection> {
    let same = provider == session.provider_id() && model == session.model();
    let selected = effort.or_else(|| same.then(|| session.selected_effort()).flatten());
    // An explicit selection applies now. A changed model otherwise uses the
    // normal config/environment/CLI precedence, not the old Session choice.
    let effective = effort
        .or_else(|| selected.filter(|s| *s == session.effort()))
        .or(startup_effort);
    let cfg = effective_config(env, effective, Some((provider, Some(model))))?;
    ensure!(
        cfg.provider == provider && cfg.model == model,
        "Selected model did not resolve"
    );
    if let Some(value) = effort {
        let value = config::Effort::parse(value)?;
        ensure!(
            value != config::Effort::None || cfg.can_disable_reasoning,
            "Selected model does not support effort none"
        );
    }
    let (replacement, mut settings) = prepare_provider(cfg, env)
        .map_err(|error| anyhow::anyhow!("{provider}/{model}: {error:#}"))?;
    settings.selected_effort = selected.map(str::to_owned);
    let label = format!(
        "{}/{} · {}",
        settings.provider, settings.model, settings.effort
    );
    let fresh = session.switch_model(replacement, settings)?;
    Ok(tui::ModelSelection { label, fresh })
}

fn compact_focus(prompt: &str) -> Option<&str> {
    let rest = prompt.trim().strip_prefix("/compact")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

fn interactive(
    mut session: Session<ChatCompletions>,
    cancel: Arc<AtomicBool>,
    env: Env,
    startup_effort: Option<String>,
) -> Result<()> {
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
            "/undo" => match session.undo(&cancel) {
                Ok(text) => eprintln!("{}", terminal_text(&text)),
                Err(error) => eprintln!("Undo failed: {error:#}"),
            },
            "/status" => {
                for line in session.status_lines() {
                    eprintln!("{}", terminal_text(&line));
                }
            }
            "/new" => match session.reset() {
                Ok(()) => eprintln!("new session {}", &session.id()[..8]),
                Err(error) => eprintln!("Could not open session: {error:#}"),
            },
            s if s.trim().is_empty() => {}
            s if tui::resume_argument(s.trim()).is_some() => {
                let prefix = tui::resume_argument(s.trim()).unwrap();
                if prefix.is_empty() {
                    let directory = config::home(&env)?.join("sessions");
                    match session::log::Log::list(&directory, &env::current_dir()?) {
                        Ok(choices) if choices.is_empty() => {
                            eprintln!("No Sessions for this directory")
                        }
                        Ok(choices) => {
                            for choice in choices {
                                eprintln!("{} · {}", choice.id, terminal_text(&choice.preview));
                            }
                        }
                        Err(error) => eprintln!("Could not list Sessions: {error:#}"),
                    }
                } else {
                    match resume_session(&mut session, &env, startup_effort.as_deref(), prefix) {
                        Ok(Some(selection)) => eprintln!("resumed session {}", &selection.id[..8]),
                        Ok(None) => eprintln!("Already in this session"),
                        Err(error) => eprintln!("Could not open session: {error:#}"),
                    }
                }
            }
            s if tui::model_argument(s.trim()).is_some()
                || tui::effort_argument(s.trim()).is_some() =>
            {
                let provider = session.provider_id().to_owned();
                let model = session.model().to_owned();
                let selection = if let Some(query) = tui::model_argument(s.trim()) {
                    match query.split_once('/') {
                        Some((provider, model))
                            if !provider.is_empty()
                                && !model.is_empty()
                                && !query.contains(char::is_whitespace) =>
                        {
                            select_model(
                                &mut session,
                                &env,
                                startup_effort.as_deref(),
                                provider,
                                model,
                                None,
                            )
                        }
                        _ => Err(anyhow::anyhow!("Usage: /model <provider>/<model>")),
                    }
                } else {
                    select_model(
                        &mut session,
                        &env,
                        startup_effort.as_deref(),
                        &provider,
                        &model,
                        tui::effort_argument(s.trim()),
                    )
                };
                match selection {
                    Ok(selection) => eprintln!(
                        "Selected model · {}{}",
                        terminal_text(&selection.label),
                        if selection.fresh {
                            " · new Session"
                        } else {
                            ""
                        }
                    ),
                    Err(error) => eprintln!("Could not select model: {error:#}"),
                }
            }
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
            s => match session.turn(
                s.into(),
                &cancel,
                &mut TurnStats::default(),
                show_session_event,
            ) {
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
        SessionEvent::Interjections(_) => {}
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
        SessionEvent::RunEnd {
            result,
            output,
            tool_summary,
            changes,
            background_id,
        } => {
            let mut end = json!({"ok": result.ok, "output": output, "changes": changes, "tool_summary": tool_summary});
            if let Some(id) = background_id {
                end["background_id"] = json!(id);
            }
            emit(json!({"run_end":end}));
        }
        SessionEvent::Background(event) => emit(json!({"background":event})),
        SessionEvent::Usage(usage) => emit(json!({"usage": usage})),
        SessionEvent::Notice(text) => emit(json!({"notice":text})),
    }
}

fn show_session_event(event: SessionEvent<'_>) {
    match event {
        SessionEvent::RunEnd {
            result, changes, ..
        } => {
            show_run(result);
            for change in changes {
                eprintln!(
                    "{} {} +{} −{}",
                    if change.created { "created" } else { "changed" },
                    terminal_text(&change.path.to_string_lossy()),
                    change.added,
                    change.removed
                );
            }
        }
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
