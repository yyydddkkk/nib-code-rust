use super::*;
use toml_edit::{DocumentMut, Item, Table, value};

fn edit(
    home: &Path,
    action: impl FnOnce(&mut DocumentMut, &FileConfig) -> Result<()>,
) -> Result<()> {
    let path = home.join("config.toml");
    let text = read_optional(&path)?.unwrap_or_default();
    let source = mcp::document(&text)?;
    let parsed = FileConfig::from_document(&source)?;
    let mut doc = source.into_mut();
    action(&mut doc, &parsed)?;
    let mut result = mcp::restore(doc.to_string())?;
    if text.contains("\r\n") && !text.replace("\r\n", "").contains('\n') {
        result = result.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    FileConfig::parse(&result)?;
    if result != text {
        atomic_write(&path, result.as_bytes(), false)?;
    }
    Ok(())
}
pub fn save_mcp(home: &Path, name: &str, enabled: bool) -> Result<()> {
    save_switch(home, "MCP", name, enabled)
}

pub fn save_skill(home: &Path, name: &str, enabled: bool) -> Result<()> {
    save_switch(home, "skills", name, enabled)
}

fn save_switch(home: &Path, section: &str, name: &str, enabled: bool) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "Invalid {section} switch name"
    );
    let path = home.join("config.toml");
    let mut text = read_optional(&path)?.unwrap_or_default();
    let (_, source) = FileConfig::parse_with_source(&text)?;
    let switches = source.as_table().get(section);
    if let Some(range) = switches.and_then(|t| t.get(name)).and_then(Item::span) {
        if text[range.clone()] == enabled.to_string() {
            return Ok(());
        }
        text.replace_range(range, &enabled.to_string());
    } else if let Some(inline) = switches.and_then(Item::as_inline_table) {
        let span = inline.span().context("Invalid switch table")?;
        let sep = if inline.is_empty() { "" } else { ", " };
        text.insert_str(span.end - 1, &format!("{sep}{name} = {enabled}"));
    } else {
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut end = text.len();
        if let Some(table) = switches {
            let start = table.span().context("Invalid switch section")?.start;
            ensure!(text[start..].starts_with('['), "Expected switch section");
            // Switch values are booleans; the next header terminates the section.
            let mut offset = start;
            for line in text[start..].split_inclusive('\n') {
                if offset > start && line.trim_start().starts_with('[') {
                    end = offset;
                    break;
                }
                offset += line.len();
            }
        }
        let mut insert = String::new();
        if end > 0 && !text[..end].ends_with('\n') {
            insert.push_str(newline);
        }
        if switches.is_none() {
            insert.push_str(&format!("[{}]{newline}", section.to_ascii_lowercase()));
        }
        insert.push_str(&format!("{name} = {enabled}{newline}"));
        text.insert_str(end, &insert);
    }
    let parsed = FileConfig::parse(&text)?;
    let saved = if section == "MCP" {
        parsed.mcp
    } else {
        parsed.skills
    };
    ensure!(saved.get(name) == Some(&enabled), "Invalid switch section");
    atomic_write(&path, text.as_bytes(), true)
}

fn set(table: &mut Table, key: &str, mut item: Item) {
    if let Some(existing) = table.get_mut(key) {
        if let (Some(old), Some(new)) = (existing.as_value(), item.as_value_mut()) {
            *new.decor_mut() = old.decor().clone();
        }
        *existing = item;
    } else {
        table.insert(key, item);
    }
}
fn remove_effort(doc: &mut DocumentMut) {
    // Preserve comments on a removed value by moving them to the next key/table.
    let Some((key, item)) = doc.as_table_mut().remove_entry("effort") else {
        return;
    };
    let prefix = key
        .leaf_decor()
        .prefix()
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let suffix = item
        .as_value()
        .and_then(|v| v.decor().suffix())
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .trim_start();
    let mut comment = prefix.to_owned();
    if suffix.starts_with('#') {
        comment.push_str(suffix);
        comment.push('\n');
    }
    if comment.is_empty() {
        return;
    }
    // toml_edit stores comments before sections in the section's decor.
    if let Some((_, next)) = doc.as_table_mut().iter_mut().find(|(_, v)| v.is_table()) {
        let decor = next.as_table_mut().unwrap().decor_mut();
        let old = decor.prefix().and_then(|s| s.as_str()).unwrap_or("");
        decor.set_prefix(format!("{comment}{old}"));
    } else {
        let old = doc.trailing().as_str().unwrap_or("");
        doc.set_trailing(format!("{comment}{old}"));
    }
}
fn set_effort(doc: &mut DocumentMut, effort: Effort) {
    if effort == Effort::Default {
        remove_effort(doc);
    } else {
        set(doc.as_table_mut(), "effort", value(effort.as_str()));
    }
}
pub fn save_codex_reuse(home: &Path, enabled: bool) -> Result<()> {
    edit(home, |doc, _| {
        set(doc.as_table_mut(), "reuse_codex_cli", value(enabled));
        Ok(())
    })
}
pub fn save_codex_fast(home: &Path, enabled: bool) -> Result<()> {
    edit(home, |doc, parsed| {
        if parsed
            .settings("codex")
            .and_then(|s| s.fast)
            .unwrap_or(false)
            == enabled
        {
            return Ok(());
        }
        if !doc.contains_key("codex") {
            doc["codex"] = Item::Table(Table::new());
        }
        let table = doc["codex"]
            .as_table_mut()
            .context("Expected Codex table")?;
        let existing = table.contains_key("fast");
        set(table, "fast", value(enabled));
        if !existing {
            table.sort_values_by(|left, _, right, _| {
                (left.get() != "fast").cmp(&(right.get() != "fast"))
            });
        }
        Ok(())
    })
}
pub fn save_effort(home: &Path, effort: Effort) -> Result<()> {
    edit(home, |doc, _| {
        set_effort(doc, effort);
        Ok(())
    })
}
pub fn save_model(home: &Path, provider: &str, model: &str, effort: Option<Effort>) -> Result<()> {
    ensure!(!model.trim().is_empty(), "Model must not be empty");
    edit(home, |doc, parsed| {
        ensure!(
            catalog::definition(provider).is_some() || parsed.settings(provider).is_some(),
            "Unknown provider"
        );
        let previous = parsed.provider.as_deref().unwrap_or("codex");
        let previous_model = parsed
            .settings(previous)
            .and_then(|s| s.model.as_deref())
            .or_else(|| catalog::definition(previous).map(|d| d.default_model));
        let changed = previous != provider || previous_model != Some(model);
        set(doc.as_table_mut(), "provider", value(provider));
        let table = if catalog::definition(provider).is_some() {
            if !doc.contains_key(provider) {
                doc[provider] = Item::Table(Table::new());
            }
            doc[provider]
                .as_table_mut()
                .context("Expected provider table")?
        } else {
            doc["providers"][provider]
                .as_table_mut()
                .context("Expected provider table")?
        };
        set(table, "model", value(model));
        if let Some(e) = effort {
            set_effort(doc, e);
        } else if changed {
            remove_effort(doc);
        }
        Ok(())
    })
}
pub fn add_endpoint(home: &Path, id: &str, settings: &Settings) -> Result<()> {
    endpoint_id(id)?;
    edit(home, |doc, parsed| {
        ensure!(parsed.settings(id).is_none(), "Name is already used");
        let mut table = Table::new();
        let protocol = match settings.protocol.context("Missing protocol")? {
            Protocol::ChatCompletions => "chat_completions",
            Protocol::Responses => "responses",
            Protocol::AnthropicMessages => "anthropic_messages",
        };
        table["protocol"] = value(protocol);
        let base = settings
            .base_url
            .as_deref()
            .context("Missing base URL")?
            .trim_end_matches('/');
        let uri = url::Url::parse(base)
            .map_err(|_| anyhow::anyhow!("Base URL must start with http:// or https://"))?;
        ensure!(
            matches!(uri.scheme(), "http" | "https")
                && uri.host().is_some()
                && uri.username().is_empty()
                && uri.password().is_none()
                && uri.query().is_none()
                && uri.fragment().is_none(),
            "Invalid base URL"
        );
        table["base_url"] = value(base);
        table["model"] = value(settings.model.as_deref().context("Missing model")?);
        table["context_window"] = value(i64::try_from(
            settings.context_window.context("Missing context window")?,
        )?);
        if let Some(e) = &settings.api_key_env {
            table["api_key_env"] = value(e);
        }
        if let Some(v) = settings.vision {
            table["vision"] = value(v);
        }
        if let Some(v) = settings.max_output {
            table["max_output"] = value(i64::from(v));
        }
        if !doc.contains_key("providers") {
            let mut parent = Table::new();
            parent.set_implicit(true);
            doc["providers"] = Item::Table(parent);
        }
        doc["providers"][id] = Item::Table(table);
        Ok(())
    })
}

#[test]
fn skill_switches_preserve_source_spans_and_validate_before_writing() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let original = concat!(
        "open = \"\"\"\r\n[skills]\r\nreview = false\r\n\"\"\"\r\n",
        "[ skills ] # preferences\r\nreview\t= false # keep\r\n# retained\r\n",
        "[mcp]\r\nreview = false\r\n[mcp.review]\r\ncommand = \"fixture\"",
    );
    fs::write(&path, original).unwrap();
    save_skill(home.path(), "review", true).unwrap();
    save_skill(home.path(), "new-skill", true).unwrap();
    let expected = original
        .replace("false # keep", "true # keep")
        .replace("[mcp]", "new-skill = true\r\n[mcp]");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    assert!(save_skill(home.path(), "bad.name", true).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);

    let invalid = "[skills]\nreview = true\nreview = false";
    fs::write(&path, invalid).unwrap();
    assert!(save_skill(home.path(), "review", false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
}

#[test]
fn skill_switches_create_or_extend_real_tables() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    save_skill(home.path(), "first", true).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[skills]\nfirst = true\n"
    );
    fs::write(&path, "skills = {first = true} # keep").unwrap();
    save_skill(home.path(), "second", true).unwrap();
    save_skill(home.path(), "first", false).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "skills = {first = false, second = true} # keep"
    );
}
