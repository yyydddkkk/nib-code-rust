mod provider;
mod sandbox;
mod session;

use anyhow::{Context, Result, bail};
use provider::ChatCompletions;
use session::Session;
use std::{
    env,
    io::{self, BufRead, IsTerminal, Write},
    process::ExitCode,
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
            "nib-rust\n\nUsage: nib [ask <prompt> | js <code> | --version]\n\nProvider: NIB_BASE_URL, NIB_MODEL, NIB_API_KEY"
        ),
        Some("js") if args.len() >= 2 => {
            let result = sandbox::run(&args[1..].join(" "));
            println!("{}", serde_json::to_string(&result)?);
            if !result.ok {
                bail!("Run failed");
            }
        }
        Some("ask") if args.len() >= 2 => {
            let mut session = connect()?;
            let answer = session.turn(args[1..].join(" "), show_run)?;
            println!("{}", terminal_text(&answer));
        }
        None => interactive(connect()?)?,
        _ => bail!("invalid arguments; see --help"),
    }
    Ok(())
}

fn connect() -> Result<Session<ChatCompletions>> {
    let base = env::var("NIB_BASE_URL")
        .context("set NIB_BASE_URL to an OpenAI-compatible Chat Completions base URL")?;
    let model = env::var("NIB_MODEL").context("set NIB_MODEL")?;
    let key = env::var("NIB_API_KEY").ok().filter(|s| !s.is_empty());
    Ok(Session::new(ChatCompletions::new(&base, model, key)?))
}

fn interactive(mut session: Session<ChatCompletions>) -> Result<()> {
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
        match line.trim_end_matches(['\r', '\n']) {
            "/quit" => break,
            "/new" => session.reset(),
            s if s.trim().is_empty() => {}
            s => match session.turn(s.into(), show_run) {
                Ok(answer) => println!("{}", terminal_text(&answer)),
                Err(error) => eprintln!("Error: {error:#}"),
            },
        }
    }
    Ok(())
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
