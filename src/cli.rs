//! Configuration-independent command line parsing.
use std::{
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Read, Write},
};

pub(crate) mod lite;
pub(crate) mod status;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const HELP: &str = "nib · a coding agent whose unit of work is a Run

Usage:
  nib [options]                         Open the TUI
  nib --lite [--offline|--live] [-c|--resume ID]  Lightweight terminal or saved Run viewer
  nib ask [options] [prompt|-]           Ask once; prompts on a terminal if omitted
  nib js [--record] <code>               Run sandbox JavaScript
  nib login [service] [--device]        Sign in or store a key; no service lists them
  nib logout <service>                  Remove nib's stored credential
  nib config show                       Show resolved configuration
  nib plugin [list|install <dir> [--path <subdir>]|uninstall <name>|on <name>|off <name>]
                                       Manage local plugins (installed disabled)
  nib extensions                       Inspect local extension metadata
  nib files <root> read|tail|diff|replace ...  Explicit offline text workflow
  nib replay                           Inspect recorded Runs offline
  nib images clear <id>                Delete stored images for an inactive Session
  nib session fork <id>                Copy committed history into a new inactive Session

Options:
  -h, --help            Show help
  -V, --version         Show version
  -c, --continue        Continue this directory's latest session
  --resume <id>         Resume a session (32 lowercase hex characters)
  --effort <level>      Set reasoning effort
  --json                Stream NDJSON events (ask only)
  --image <path>        Attach a local image (ask only; repeat up to 4)

Image storage: 100 MiB and 1024 files per Session; duplicates reuse storage.
Images clear removes stored pixels, not history; old images may become unavailable.
No automatic pruning. Inspect nonstandard storage manually if clear refuses it.

TUI: Enter sends · Shift+Enter adds a line · Esc cancels · Ctrl+O opens latest details

Development isolation: NIB_HOME defaults to ~/.nib-rust, not ~/.nib.
CODEX_HOME defaults to $NIB_HOME/codex; set it explicitly to use another store.

Lite: /help, /status, /run N, /new, /quit. Each live prompt starts one owned worker.
  Terminals default to live. Pipes default to read-only; --live explicitly enables Turns.
  --offline never contacts a provider and requires explicit NIB_HOME for saved history.
Plugin execution and in-place updates require further integration.
";

#[derive(Debug, PartialEq, Eq)]
pub enum Resume {
    Latest,
    Id(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub effort: Option<String>,
    pub resume: Option<Resume>,
    pub images: Vec<std::path::PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Login(Vec<String>),
    Logout(Vec<String>),
    ConfigShow,
    Extensions(Vec<String>),
    Files(Vec<String>),
    Replay(Vec<String>),
    Lite {
        selection: Option<Resume>,
        live: bool,
    },
    ClearImages(String),
    ForkSession(String),
    Js {
        code: String,
        record: bool,
    },
    Ask {
        options: Options,
        json: bool,
        prompt: Option<String>,
    },
    Interactive(Options),
}

#[derive(Debug)]
pub struct Error {
    pub message: String,
    pub code: Option<&'static str>,
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
        }
    }

    fn invalid() -> Self {
        Self {
            message: "Invalid arguments · run nib --help".into(),
            code: Some("InvalidArguments"),
        }
    }

    fn utf8() -> Self {
        Self::new("Prompt is not valid UTF-8")
    }

    fn effort() -> Self {
        Self::new(
            "Use --effort default|off|none|minimal|low|medium|high|xhigh|max (model support varies).",
        )
    }

    pub fn machine_message(&self) -> &str {
        self.code.unwrap_or(&self.message)
    }
}

fn validate_session_id(id: &str) -> Result<(), Error> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::new(
            "Session ID must be exactly 32 lowercase hexadecimal characters.",
        ));
    }
    Ok(())
}

pub fn json_requested(args: &[OsString]) -> bool {
    args.first().is_some_and(|arg| arg == "ask")
        && args
            .iter()
            .skip(1)
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--json")
}

pub fn parse(args: Vec<OsString>) -> Result<Command, Error> {
    if args.first().is_some_and(|arg| arg == "plugin")
        && args.get(1).is_some_and(|arg| arg == "--help")
        && args.len() == 2
    {
        return Ok(Command::Extensions(vec!["plugin".into(), "--help".into()]));
    }
    // Lite has its own grammar and line commands, before global help or ask.
    if args.first().is_some_and(|arg| arg == "--lite") {
        let (live, rest) = match &args[1..] {
            [flag, rest @ ..] if flag == "--live" => (true, rest),
            [flag, rest @ ..] if flag == "--offline" => (false, rest),
            rest => (
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                rest,
            ),
        };
        let selection = match rest {
            [] => None,
            [flag] if flag == "-c" || flag == "--continue" => Some(Resume::Latest),
            [flag, id] if flag == "--resume" => {
                let id = id.to_str().ok_or_else(Error::utf8)?;
                validate_session_id(id)?;
                Some(Resume::Id(id.to_owned()))
            }
            _ => return Err(Error::invalid()),
        };
        return Ok(Command::Lite { selection, live });
    }
    // Metadata is usable even with broken configuration or non-UTF-8 input.
    if args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "-h" || arg == "--help")
    {
        return Ok(Command::Help);
    }
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.into_string().map_err(|_| Error::utf8()))
        .collect::<Result<_, _>>()?;
    let first = args.first().map(String::as_str);
    match first {
        Some("-V" | "--version") if args.len() == 1 => return Ok(Command::Version),
        Some("login") => return Ok(Command::Login(args[1..].to_vec())),
        Some("logout") => return Ok(Command::Logout(args[1..].to_vec())),
        Some("config") if args.len() == 2 && args[1] == "show" => return Ok(Command::ConfigShow),
        Some("js") => {
            let record = args.get(1).is_some_and(|arg| arg == "--record");
            let start = if record { 2 } else { 1 };
            if args.len() <= start {
                return Err(Error::invalid());
            }
            return Ok(Command::Js {
                code: args[start..].join(" "),
                record,
            });
        }
        Some("plugin") => return Ok(Command::Extensions(args)),
        Some("extensions") if args.get(1).is_some_and(|a| a == "plugin") => {
            return Err(Error::invalid());
        }
        Some("extensions") => return Ok(Command::Extensions(args[1..].to_vec())),
        Some("files") => return Ok(Command::Files(args[1..].to_vec())),
        Some("replay") => return Ok(Command::Replay(args[1..].to_vec())),
        Some("images") if args.len() == 3 && args[1] == "clear" => {
            return Ok(Command::ClearImages(args[2].clone()));
        }
        Some("images") => return Err(Error::invalid()),
        Some("session") if args.len() == 3 && args[1] == "fork" => {
            return Ok(Command::ForkSession(args[2].clone()));
        }
        Some("session") => return Err(Error::invalid()),
        Some("update") => {
            return Err(Error::new("Command unavailable in this implementation"));
        }
        _ => {}
    }
    let mut ask = false;
    let mut json = false;
    let mut options = Options::default();
    let mut prompt = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "ask" if !ask => ask = true,
            "--json" if ask => json = true,
            "--image" if ask => {
                if options.images.len() >= nib::image::MAX_PER_RUN {
                    return Err(Error::new("At most 4 images per ask"));
                }
                let path = args.next().ok_or_else(Error::invalid)?;
                if path.is_empty() || path.starts_with("-") {
                    return Err(Error::invalid());
                }
                options.images.push(path.into());
            }
            "-c" | "--continue" => {
                if options.resume.is_some() {
                    return Err(Error::new("Conflicting resume options"));
                }
                options.resume = Some(Resume::Latest);
            }
            "--resume" => {
                if options.resume.is_some() {
                    return Err(Error::new("Conflicting resume options"));
                }
                let id = args.next().ok_or_else(|| Error::new("MissingSessionId"))?;
                validate_session_id(&id)?;
                options.resume = Some(Resume::Id(id));
            }
            "--effort" => {
                let value = args.next().ok_or_else(Error::effort)?;
                nib::config::Effort::parse(&value).map_err(|_| Error::effort())?;
                options.effort = Some(value);
            }
            "--" if ask => {
                prompt.extend(args);
                break;
            }
            "--agent-input" if ask => return Err(Error::new("Agent input is not available")),
            other if other.starts_with('-') && other != "-" => {
                return Err(Error::new(format!(
                    "Unknown option: {other} · run nib --help"
                )));
            }
            _ if ask => prompt.push(arg),
            _ => return Err(Error::invalid()),
        }
    }
    if ask {
        Ok(Command::Ask {
            options,
            json,
            prompt: (!prompt.is_empty()).then(|| prompt.join(" ")),
        })
    } else {
        Ok(Command::Interactive(options))
    }
}

/// None indicates EOF or whitespace at the interactive one-line prompt.
pub fn read_prompt(prompt: Option<String>, json: bool) -> Result<Option<String>, Error> {
    let stdin = io::stdin();
    match prompt.as_deref() {
        Some("-") => {
            let mut bytes = Vec::new();
            stdin
                .lock()
                .read_to_end(&mut bytes)
                .map_err(|e| Error::new(e.to_string()))?;
            Ok(Some(String::from_utf8(bytes).map_err(|_| Error::utf8())?))
        }
        Some(_) => Ok(prompt),
        None if !json && stdin.is_terminal() => {
            let bytes = read_terminal_line(&stdin).map_err(|e| Error::new(e.to_string()))?;
            let line = String::from_utf8(bytes).map_err(|_| Error::utf8())?;
            let line = line.trim_end_matches(['\r', '\n']);
            Ok((!line.trim().is_empty()).then(|| line.to_owned()))
        }
        None => Err(Error {
            message: "Missing prompt · run nib --help".into(),
            code: Some("MissingPrompt"),
        }),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod macos_prompt;

fn read_terminal_line(stdin: &io::Stdin) -> io::Result<Vec<u8>> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mode = macos_prompt::InputMode::enable(stdin)?;
    let result = (|| {
        eprint!("nib > ");
        io::stderr().flush()?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(mode) = &mode {
            return mode.read();
        }
        let mut bytes = Vec::new();
        stdin.lock().read_until(b'\n', &mut bytes)?;
        Ok(bytes)
    })();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(mode) = mode {
        mode.finish()?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn command(args: &[&str]) -> Result<Command, Error> {
        parse(args.iter().map(OsString::from).collect())
    }

    #[test]
    fn development_defaults_are_opt_in() {
        use nib::config::{Env, codex_home, development_env, home};
        use std::path::Path;
        let env = Env::from([
            ("HOME".into(), "/fictional".into()),
            ("USERPROFILE".into(), "/fictional".into()),
        ]);
        let root = Path::new("/fictional");
        assert_eq!(home(&env).unwrap(), root.join(".nib"));
        assert_eq!(codex_home(&env).unwrap(), root.join(".codex"));
        let dev = development_env(env.clone()).unwrap();
        assert_eq!(home(&dev).unwrap(), root.join(".nib-rust"));
        assert_eq!(codex_home(&dev).unwrap(), root.join(".nib-rust/codex"));
        assert_eq!(development_env(dev.clone()).unwrap(), dev);
        assert_eq!(home(&env).unwrap(), root.join(".nib"));

        let explicit = Env::from([
            ("NIB_HOME".into(), "/test/nib".into()),
            ("CODEX_HOME".into(), "/test/codex".into()),
            ("NIB_API_KEY".into(), "synthetic".into()),
        ]);
        assert_eq!(development_env(explicit.clone()).unwrap(), explicit);
        let mut only_nib = explicit;
        only_nib.remove("CODEX_HOME");
        assert_eq!(
            codex_home(&development_env(only_nib).unwrap()).unwrap(),
            Path::new("/test/nib").join("codex")
        );
        assert!(development_env(Env::new()).is_err());
    }

    #[test]
    fn options_before_and_after_ask() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            command(&["--effort", "high", "ask", "hello", "--resume", id, "--json"]).unwrap(),
            Command::Ask {
                options: Options {
                    effort: Some("high".into()),
                    resume: Some(Resume::Id(id.into())),
                    images: vec![]
                },
                prompt: Some("hello".into()),
                json: true
            }
        );
        assert_eq!(
            command(&["ask", "--", "--help"]).unwrap(),
            Command::Ask {
                options: Options::default(),
                prompt: Some("--help".into()),
                json: false
            }
        );
        assert!(command(&["-c", "--resume", id]).is_err());
        assert!(command(&["--resume", "../outside"]).is_err());
        assert!(command(&["--effort", "invalid"]).is_err());
    }
}
