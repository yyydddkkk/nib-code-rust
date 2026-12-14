//! Local package publication. Only the small registry record is mutable:
//! Session snapshots refer directly to a unique, retained store directory.
use super::{Package, catalog, installed_root, no_links, registered, valid_package_name};
use crate::{
    config,
    extensions::{JSON_LIMIT, Settings, read_text},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::Write,
    path::{Component, Path},
};

/// Resolve only the home variables, never provider or credential settings.
pub fn switch_home() -> Result<std::path::PathBuf> {
    let env = config::development_env(
        ["NIB_HOME", "HOME", "USERPROFILE"]
            .into_iter()
            .filter_map(|key| std::env::var_os(key).map(|value| (key, value)))
            .map(|(key, value)| {
                Ok((
                    key.into(),
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("Invalid home path"))?,
                ))
            })
            .collect::<Result<_>>()?,
    )?;
    let home = std::path::absolute(config::home(&env)?)?;
    no_links(&home.join("config.toml"))?;
    Ok(home)
}

pub fn set_plugin_enabled(home: &Path, name: &str, enabled: bool) -> Result<Option<Package>> {
    ensure!(valid_package_name(name), "InvalidPluginName");
    // A broken or removed installation must still be possible to disable.
    let package = match registered(home, name) {
        Ok(package) => Some(package),
        Err(_) if !enabled => None,
        Err(e) => return Err(e),
    };
    save_switch(home, name, enabled)?;
    Ok(package)
}

pub(in crate::extensions) fn cli(args: &[String]) -> Result<()> {
    if args == ["--help"] {
        println!(
            "Usage: nib plugin [list|install <path> [--path <subdir>]|uninstall <name>|on <name>|off <name>]\nInstalled plugins are disabled. Switches apply to new sessions."
        );
        return Ok(());
    }
    let home = switch_home()?;
    match args {
        [] => print!("{}", catalog(&home, false)?),
        [cmd] if cmd == "list" => print!("{}", catalog(&home, false)?),
        [cmd, source, rest @ ..] if cmd == "install" => {
            let sub = match rest {
                [] => None,
                [flag, sub] if flag == "--path" => Some(sub.as_str()),
                _ => bail!("InvalidArguments"),
            };
            let package = install(&home, source, sub)?;
            print!(
                "{} installed · disabled\n{}",
                package.name,
                package.description("")
            );
        }
        [cmd, name] if cmd == "uninstall" => {
            installed_root(&home, name)?;
            save_switch(&home, name, false)?;
            fs::remove_file(home.join("plugins/installed").join(name))?;
            println!("{name} uninstalled · existing sessions keep their snapshot");
        }
        [cmd, name] if cmd == "on" || cmd == "off" => {
            let description = match set_plugin_enabled(&home, name, cmd == "on")? {
                Some(package) => package.description(""),
                None => "0 skills · 0 commands · 0 MCP servers\n".into(),
            };
            println!("{name} · {cmd}\n{description}Applies to new sessions.");
        }
        _ => bail!("InvalidArguments"),
    }
    Ok(())
}

fn save_switch(home: &Path, name: &str, enabled: bool) -> Result<()> {
    let path = home.join("config.toml");
    no_links(&path)?;
    let mut text = if path.try_exists()? {
        read_text(&path, JSON_LIMIT)?
    } else {
        String::new()
    };
    let (parsed, doc) = config::FileConfig::parse_with_source(&text)?;
    if parsed.plugins.get(name) == Some(&enabled) {
        return Ok(());
    }
    let plugins = doc.as_table().get("plugins");
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    if let Some(span) = plugins.and_then(|t| t.get(name)).and_then(|v| v.span()) {
        text.replace_range(span, &enabled.to_string());
    } else if let Some(table) = plugins {
        let span = table.span().context("Invalid plugins section")?;
        if let Some(inline) = table.as_inline_table() {
            let sep = if inline.is_empty() { "" } else { ", " };
            text.insert_str(span.end - 1, &format!("{sep}{name} = {enabled}"));
        } else {
            ensure!(
                text[span.start..].starts_with('['),
                "Invalid plugins section"
            );
            // Plugin switches are booleans. Append after existing switches
            // and comments, immediately before the next section header.
            let mut end = span.start;
            for line in text[span.start..].split_inclusive('\n') {
                if end > span.start && line.trim_start().starts_with('[') {
                    break;
                }
                end += line.len();
            }
            let prefix = if text[..end].ends_with('\n') {
                ""
            } else {
                newline
            };
            text.insert_str(end, &format!("{prefix}{name} = {enabled}{newline}"));
        }
    } else {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push_str(newline);
        }
        text.push_str(&format!("[plugins]{newline}{name} = {enabled}{newline}"));
    }
    let settings = Settings::parse(&text)?;
    ensure!(
        settings.plugins.contains(name) == enabled,
        "Invalid plugins section"
    );
    fs::create_dir_all(home)?;
    let mut tmp = tempfile::NamedTempFile::new_in(home)?;
    ensure!(text.len() <= JSON_LIMIT, "FileTooLarge");
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

fn install(home: &Path, source: &str, sub: Option<&str>) -> Result<Package> {
    ensure!(
        !source.is_empty() && !source.contains("://") && !source.starts_with("git@"),
        "InvalidPluginPath"
    );
    let mut source = std::path::absolute(source)?;
    if let Some(sub) = sub {
        ensure!(
            !sub.is_empty()
                && Path::new(sub)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "InvalidPluginPath"
        );
        source.push(sub);
    }
    no_links(&source)?;
    let canonical_source = fs::canonicalize(&source)?;
    let store = home.join("plugins/store");
    let registry = home.join("plugins/installed");
    no_links(&store)?;
    no_links(&registry)?;
    fs::create_dir_all(&store)?;
    ensure!(
        !fs::canonicalize(&store)?.starts_with(&canonical_source),
        "InvalidPluginPath"
    );

    let mut random = [0; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
        .map_err(|_| anyhow::anyhow!("Plugin ID generation failed"))?;
    let id = format!("{:032x}", u128::from_be_bytes(random));
    // Exclusive creation, automatically removed on every pre-publication error.
    let payload = tempfile::Builder::new()
        .prefix(&id)
        .rand_bytes(0)
        .tempdir_in(&store)?;
    copy_package(&source, payload.path())?;
    let package = Package::load(payload.path())?;
    let root = package.root.to_str().context("InvalidPluginPath")?;
    ensure!(
        root.len() < 4096 && !root.contains(['\r', '\n']),
        "InvalidPluginPath"
    );
    fs::create_dir_all(&registry)?;
    let record = registry.join(&package.name);
    no_links(&record)?;
    ensure!(!record.try_exists()?, "PluginAlreadyInstalled");
    let mut tmp = tempfile::NamedTempFile::new_in(&registry)?;
    writeln!(tmp, "{root}")?;
    tmp.as_file().sync_all()?;
    save_switch(home, &package.name, false)?;
    tmp.persist_noclobber(record)?;
    let _ = payload.keep();
    Ok(package)
}

#[cfg(not(unix))]
fn copy_package(_: &Path, _: &Path) -> Result<()> {
    bail!("No-follow plugin installation unavailable")
}

#[cfg(unix)]
fn copy_package(source: &Path, target: &Path) -> Result<()> {
    use nix::{
        dir::Dir,
        fcntl::{AtFlags, OFlag, openat},
        sys::stat::{Mode, SFlag, fstatat},
    };
    use std::{
        ffi::OsStr,
        fs::File,
        io::{self, Read},
        os::unix::ffi::OsStrExt,
    };
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let mut dir = File::open("/")?;
    for name in source.iter().skip(1) {
        dir = openat(&dir, name, flags, Mode::empty())?.into();
    }

    fn copy(
        dir: &File,
        target: &Path,
        depth: usize,
        entries: &mut usize,
        bytes: &mut u64,
    ) -> Result<()> {
        ensure!(depth <= 64, "PluginTooLarge");
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let mut stream = Dir::openat(dir, ".", flags | OFlag::O_DIRECTORY, Mode::empty())?;
        for entry in stream.iter() {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b".." | b".git") {
                continue;
            }
            *entries = entries.checked_sub(1).context("PluginTooLarge")?;
            let path = target.join(OsStr::from_bytes(name.to_bytes()));
            let stat = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
            let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            if kind == SFlag::S_IFDIR {
                let child = openat(dir, name, flags | OFlag::O_DIRECTORY, Mode::empty())?.into();
                fs::create_dir(&path)?;
                copy(&child, &path, depth + 1, entries, bytes)?;
            } else {
                ensure!(kind == SFlag::S_IFREG, "PluginSpecialFile");
                let input: File =
                    openat(dir, name, flags | OFlag::O_NONBLOCK, Mode::empty())?.into();
                let meta = input.metadata()?;
                ensure!(meta.is_file(), "PluginSpecialFile");
                ensure!(meta.len() <= *bytes, "PluginTooLarge");
                let mut output = File::create_new(path)?;
                let copied = io::copy(&mut input.take(*bytes + 1), &mut output)?;
                *bytes = bytes.checked_sub(copied).context("PluginTooLarge")?;
            }
        }
        Ok(())
    }
    let mut entries = crate::extensions::ENTRY_LIMIT;
    let mut bytes = 64 * 1024 * 1024;
    copy(&dir, target, 0, &mut entries, &mut bytes)
}
