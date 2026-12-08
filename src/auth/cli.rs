//! Narrow CLI adapter for key storage and mock OAuth.
use super::{Lookup, Source, Store, oauth, save_key, sign_out};
use crate::config::{self, Env, FileConfig, catalog};
use anyhow::{Context, Result, ensure};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    sync::atomic::AtomicBool,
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
fn line(reader: &mut impl BufRead) -> Result<String> {
    let mut text = String::new();
    // Limit stdin to a reasonable credential line.
    std::io::Read::take(&mut *reader, 65537).read_line(&mut text)?;
    ensure!(text.len() <= 65536, "Input too long");
    Ok(text.trim().into())
}
fn secret(reader: &mut impl BufRead) -> Result<String> {
    if !io::stdin().is_terminal() {
        return line(reader);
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
        line(reader)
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
    let home = config::home(env)?;
    let file = FileConfig::load(&home)?;
    let services = services(&file);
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
            println!("{}  {:<12} {}", i + 1, name, c.source.description());
        }
        print!("Service (name or number): ");
        io::stdout().flush()?;
        let wanted = line(&mut reader)?;
        if let Ok(n) = wanted.parse::<usize>() {
            services
                .get(n.wrapping_sub(1))
                .copied()
                .context("Unknown service")?
        } else {
            select_name(&services, &wanted)?
        }
    };
    if id == "codex" {
        let issuer = oauth::MockIssuer::new(
            env.get("NIB_AUTH_ISSUER")
                .context("This migration slice requires a local NIB_AUTH_ISSUER")?,
        )?;
        println!("Waiting for ChatGPT sign-in · Ctrl+C cancels");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let tokens = if !args.iter().any(|arg| arg == "--device")
            && !env.contains_key("NIB_AUTH_NO_BROWSER")
            && let Some(port) = env.get("NIB_AUTH_PORT")
        {
            let port = port.parse::<u16>().context("Invalid NIB_AUTH_PORT")?;
            runtime.block_on(issuer.browser_login(port, cancel, |url| {
                println!("Open {url}");
                let _ = io::stdout().flush();
            }))?
        } else {
            runtime.block_on(issuer.device_login(cancel, |device| {
                println!(
                    "Open {}\nEnter code {}",
                    device.verification_url, device.user_code
                );
                let _ = io::stdout().flush();
            }))?
        };
        let stamp = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)?;
        oauth::save_login(&home, &tokens, &stamp)?;
        let claims = oauth::claims(&tokens.id_token);
        let label = match claims["https://api.openai.com/auth"]["chatgpt_plan_type"].as_str() {
            Some("plus") => "ChatGPT Plus",
            Some("pro") => "ChatGPT Pro",
            Some("free") => "ChatGPT Free",
            _ => "ChatGPT",
        };
        println!("Codex · signed in · {label}");
    } else {
        print!("{name} API key: ");
        io::stdout().flush()?;
        let key = secret(&mut reader)?;
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::Acquire),
            "Sign-in canceled"
        );
        save_key(&home, id, &key)?;
        println!("{name} · key stored");
    }
    Ok(())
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
