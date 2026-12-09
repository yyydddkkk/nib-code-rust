//! Narrow CLI adapter for key storage and mock OAuth.
use super::{Lookup, Source, Store, oauth, save_key, sign_out};
use crate::config::{self, Env, FileConfig, catalog};
use anyhow::{Context, Result, ensure};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    sync::atomic::{AtomicBool, Ordering},
};

fn services(file: &FileConfig) -> Vec<(&str, &str)> {
    catalog::STARTUP_ORDER
        .iter()
        .map(|id| {
            let d = catalog::definition(id).unwrap();
            (d.id, d.name)
        })
        .chain(
            file.providers
                .iter()
                .filter(|(id, _)| catalog::definition(id).is_none())
                .map(|(id, _)| (id.as_str(), id.as_str())),
        )
        .collect()
}
fn line(reader: &mut impl BufRead, cancel: &AtomicBool) -> Result<String> {
    #[cfg(unix)]
    if io::stdin().is_terminal() {
        use nix::{
            errno::Errno,
            poll::{PollFd, PollFlags, poll},
            unistd::read,
        };
        use std::os::fd::AsFd;
        let stdin = io::stdin();
        let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        let mut bytes = vec![0; 65537];
        loop {
            if cancel.load(Ordering::Acquire) {
                return Ok(String::new());
            }
            match poll(&mut fds, 100_u16) {
                Ok(0) | Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            if cancel.load(Ordering::Acquire) {
                return Ok(String::new());
            }
            match read(&stdin, &mut bytes) {
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
                Ok(n) => {
                    ensure!(n <= 65536, "Input too long");
                    bytes.truncate(n);
                    let text = String::from_utf8(bytes).context("Input is not valid UTF-8")?;
                    return Ok(text.trim().into());
                }
            }
        }
    }
    let mut text = String::new();
    // Limit stdin to a reasonable credential line.
    std::io::Read::take(&mut *reader, 65537).read_line(&mut text)?;
    ensure!(text.len() <= 65536, "Input too long");
    Ok(text.trim().into())
}
fn secret(reader: &mut impl BufRead, name: &str, cancel: &AtomicBool) -> Result<String> {
    if !io::stdin().is_terminal() {
        print!("{name} API key: ");
        io::stdout().flush()?;
        return line(reader, cancel);
    }
    #[cfg(unix)]
    {
        use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
        let stdin = io::stdin();
        let saved = tcgetattr(&stdin)?;
        let mut quiet = saved.clone();
        quiet.local_flags.remove(LocalFlags::ECHO);
        tcsetattr(&stdin, SetArg::TCSANOW, &quiet)?;
        struct Restore<'a>(&'a io::Stdin, nix::sys::termios::Termios);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ = tcsetattr(self.0, SetArg::TCSANOW, &self.1);
                let _ = writeln!(io::stdout());
            }
        }
        let _restore = Restore(&stdin, saved);
        // The prompt is visible only after echo is disabled.
        print!("{name} API key: ");
        io::stdout().flush()?;
        line(reader, cancel)
    }
    #[cfg(not(unix))]
    anyhow::bail!("Use stdin from a private pipe for key entry on this platform")
}
fn stores(env: &Env, home: &std::path::Path) -> (Store, Store) {
    let nib = Store::load(&home.join("auth.json")).unwrap_or_default();
    let codex = config::codex_home(env)
        .ok()
        .and_then(|h| Store::load(&h.join("auth.json")).ok())
        .unwrap_or_default();
    (nib, codex)
}
fn select_name<'a>(services: &[(&'a str, &'a str)], wanted: &str) -> Result<(&'a str, &'a str)> {
    services
        .iter()
        .copied()
        .find(|(id, name)| *id == wanted || name.eq_ignore_ascii_case(wanted))
        .context("Unknown service")
}
pub fn login(env: &Env, args: &[String], cancel: &AtomicBool) -> Result<()> {
    login_inner(env, args, cancel, false, false).map(|_| ())
}

/// Interactive first-run login; no Session is created until the user signs in.
pub fn first_run(env: &Env, cancel: &AtomicBool, reuse_local_codex: bool) -> Result<bool> {
    println!("Not signed in · Choose a service to get started");
    let Some(id) = login_inner(env, &[], cancel, true, reuse_local_codex)? else {
        return Ok(false);
    };
    let home = config::home(env)?;
    let file = FileConfig::load(&home)?;
    let (nib, codex) = stores(env, &home);
    let mut selected = env.clone();
    selected.insert("NIB_PROVIDER".into(), id.clone());
    let lookup = Lookup {
        env: &selected,
        nib: &nib,
        codex: &codex,
    };
    let cfg = file.resolve(&selected, &lookup, None)?;
    config::save_model(&home, &id, &cfg.model, None)?;
    Ok(true)
}

fn login_inner(
    env: &Env,
    args: &[String],
    cancel: &AtomicBool,
    guided: bool,
    reuse_local_codex: bool,
) -> Result<Option<String>> {
    let home = config::home(env)?;
    let file = FileConfig::load(&home)?;
    let mut services = services(&file);
    if guided && let Some(explicit) = env.get("NIB_PROVIDER") {
        services.retain(|(id, _)| *id == explicit);
        if services.is_empty()
            && let Some(def) = catalog::definition(explicit)
        {
            services.push((def.id, def.name));
        }
    }
    let mut selected = None;
    for arg in args {
        if arg == "--device" {
            continue;
        }
        ensure!(
            !arg.starts_with('-') && selected.is_none(),
            "Usage: nib login [service] [--device]"
        );
        selected = Some(arg.clone());
    }
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let (id, name) = if let Some(wanted) = selected {
        select_name(&services, &wanted)?
    } else {
        let (nib, codex) = stores(env, &home);
        let lookup = Lookup {
            env,
            nib: &nib,
            codex: &codex,
        };
        for (i, (id, name)) in services.iter().enumerate() {
            let c = lookup.select(id, file.settings(id).and_then(|s| s.api_key_env.as_deref()));
            let description = if guided && *id == "codex" && !env.contains_key("NIB_AUTH_ISSUER") {
                if reuse_local_codex {
                    "reuse existing Codex CLI login".into()
                } else {
                    "browser sign-in unavailable in this build".into()
                }
            } else {
                c.source.description()
            };
            println!("{}  {:<12} {}", i + 1, name, description);
        }
        loop {
            print!(
                "{}",
                if guided {
                    "Service (name or number, Enter/Ctrl+C to cancel): "
                } else {
                    "Service (name or number): "
                }
            );
            io::stdout().flush()?;
            let wanted = line(&mut reader, cancel)?;
            if guided && (wanted.is_empty() || cancel.load(Ordering::Acquire)) {
                return Ok(None);
            }
            let service = if let Ok(n) = wanted.parse::<usize>() {
                services
                    .get(n.wrapping_sub(1))
                    .copied()
                    .context("Unknown service")
            } else {
                select_name(&services, &wanted)
            };
            match service {
                Ok(("codex", _)) if guided && !env.contains_key("NIB_AUTH_ISSUER") => {
                    if reuse_local_codex {
                        let codex_home = config::default_codex_home(env)?;
                        let mut selected = env.clone();
                        selected.insert("NIB_PROVIDER".into(), "codex".into());
                        let lookup = Lookup {
                            env: &selected,
                            nib: &nib,
                            codex: &codex,
                        };
                        let cfg = file.resolve(&selected, &lookup, None)?;
                        println!(
                            "Reuse Codex CLI login at {} for {}?",
                            codex_home.display(),
                            cfg.base_url
                        );
                        print!("Read existing login without copying tokens? [y/N]: ");
                        io::stdout().flush()?;
                        let confirmation = line(&mut reader, cancel)?;
                        if cancel.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        if !matches!(confirmation.to_ascii_lowercase().as_str(), "y" | "yes") {
                            continue;
                        }
                        // The first and only probe of the user's external
                        // store is after consent. Never copy or print tokens.
                        if Store::load(&codex_home.join("auth.json"))
                            .ok()
                            .and_then(|s| s.tokens())
                            .is_some()
                        {
                            config::save_codex_reuse(&home, true)?;
                            println!("Codex · using local Codex CLI login");
                            return Ok(Some("codex".into()));
                        }
                        println!(
                            "No usable Codex CLI login found. Sign in with the Codex CLI first or choose another service."
                        );
                    } else {
                        println!(
                            "Codex browser sign-in is unavailable in this build. Choose an API-key service or cancel."
                        );
                    }
                }
                Ok(service) => break service,
                Err(error) if guided => println!("{error}"),
                Err(error) => return Err(error),
            }
        }
    };
    if id == "codex" {
        let issuer = oauth::Issuer::new(
            env.get("NIB_AUTH_ISSUER")
                .map(String::as_str)
                .unwrap_or(oauth::DEFAULT_ISSUER),
        )?;
        println!("Waiting for ChatGPT sign-in · Ctrl+C cancels");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let device_prompt = |device: &oauth::DeviceCode| {
            println!(
                "Open {}\nEnter code {}",
                device.verification_url, device.user_code
            );
            let _ = io::stdout().flush();
        };
        let tokens = if !args.iter().any(|arg| arg == "--device")
            && !env.contains_key("NIB_AUTH_NO_BROWSER")
        {
            let port = env
                .get("NIB_AUTH_PORT")
                .map(|value| value.parse::<u16>().context("Invalid NIB_AUTH_PORT"))
                .transpose()?
                .unwrap_or(1455);
            let result = runtime.block_on(issuer.browser_login(port, cancel, |url| {
                println!("Open {url}");
                let _ = io::stdout().flush();
                if !issuer.is_mock() {
                    open_browser(url);
                }
            }));
            match result {
                Err(error)
                    if error.downcast_ref::<io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                        )
                    }) =>
                {
                    runtime.block_on(issuer.device_login(cancel, device_prompt))?
                }
                other => other?,
            }
        } else {
            runtime.block_on(issuer.device_login(cancel, device_prompt))?
        };
        let stamp = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)?;
        oauth::save_login(&home, &tokens, &stamp)?;
        let label = oauth::plan_label(&tokens.id_token);
        println!("Codex · signed in · {label}");
    } else {
        let key = secret(&mut reader, name, cancel)?;
        if guided && (key.is_empty() || cancel.load(Ordering::Acquire)) {
            return Ok(None);
        }
        ensure!(!cancel.load(Ordering::Acquire), "Sign-in canceled");
        save_key(&home, id, &key)?;
        println!("{name} · key stored");
    }
    Ok(Some(id.into()))
}

fn open_browser(url: &str) {
    // The callback URL remains printed even if no desktop opener is installed.
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "linux") {
        "xdg-open"
    } else {
        return;
    };
    if let Ok(mut child) = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}
pub fn logout(env: &Env, args: &[String]) -> Result<()> {
    ensure!(args.len() == 1, "Usage: nib logout <service>");
    let home = config::home(env)?;
    let file = FileConfig::load(&home)?;
    let services = services(&file);
    let (id, name) = select_name(&services, &args[0])?;
    let removed = sign_out(&home, id)?;
    let (nib, codex) = stores(env, &home);
    let lookup = Lookup {
        env,
        nib: &nib,
        codex: &codex,
    };
    let credential = lookup.select(id, file.settings(id).and_then(|s| s.api_key_env.as_deref()));
    print!(
        "{name} · {}",
        if removed {
            "signed out"
        } else {
            "nothing stored by nib"
        }
    );
    match credential.source {
        Source::Environment(name) => print!(" · key still set in {name}"),
        Source::CodexCli => print!(" · Codex CLI login kept"),
        _ => {}
    }
    println!();
    Ok(())
}
