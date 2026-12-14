use super::*;
use std::borrow::Cow;
use toml_edit::Document;

pub(super) type Source<'a> = Document<Cow<'a, str>>;

fn diagnostic(text: &str, offset: usize, message: impl std::fmt::Display) -> anyhow::Error {
    let line = text.as_bytes()[..offset]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1;
    anyhow::anyhow!("config.toml:{line}: {message}")
}

// Zig stores [mcp] switches separately from [mcp.id] declarations. Give the
// former a private root of the same width so all source spans stay valid.
// Only trust a candidate if the TOML parser identifies it as a root key:
// comments and multiline strings can also contain section-looking lines.
pub(super) fn document<'a>(text: &'a str) -> Result<Source<'a>> {
    let parse = |input: Cow<'a, str>| {
        Document::parse(input).map_err(|err| {
            let offset = err.span().map_or(0, |s| s.start);
            diagnostic(text, offset, "Invalid TOML configuration")
        })
    };
    let mut probe = Cow::Borrowed(text);
    let mut candidates = 0;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some((name, _)) = line
            .trim_start()
            .strip_prefix('[')
            .and_then(|s| s.split_once(']'))
            && name.trim() == "mcp"
        {
            candidates += 1;
            let start = offset + line.find("mcp").unwrap();
            probe.to_mut().replace_range(start..start + 3, "MCP");
        }
        offset += line.len();
    }
    let doc = parse(probe)?;
    let Some(span) = doc.as_table().key("MCP").and_then(|k| k.span()) else {
        return if candidates == 0 {
            Ok(doc)
        } else {
            parse(Cow::Borrowed(text))
        };
    };
    ensure!(&text[span.clone()] == "mcp", "Unknown MCP section");
    if candidates == 1 {
        return Ok(doc);
    }
    // Other candidates were string contents. Reparse with only the real header changed.
    let mut normalized = text.to_owned();
    normalized.replace_range(span, "MCP");
    parse(Cow::Owned(normalized))
}

pub(super) fn restore(mut output: String) -> Result<String> {
    let doc = Document::parse(output.as_str())
        .map_err(|_| anyhow::anyhow!("Invalid edited configuration"))?;
    if let Some(span) = doc.as_table().key("MCP").and_then(|k| k.span()) {
        output.replace_range(span, "mcp");
    }
    Ok(output)
}

fn check_table<'a>(
    doc: &Source<'_>,
    item: &'a toml_edit::Item,
    name: &str,
) -> Result<(&'a toml_edit::Table, usize)> {
    let text: &str = doc.raw();
    let table = item.as_table().context("Expected MCP section")?;
    let span = table.span().context("Expected MCP section")?;
    let header = text[span.start..]
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'));
    if !header.is_some_and(|(key, _)| key.trim() == name) {
        return Err(diagnostic(text, span.start, "Invalid MCP section"));
    }
    for (key, value) in table {
        let source = table
            .key(key)
            .and_then(|k| k.span())
            .context("Expected bare key")?;
        if text[source.clone()] != *key || !value.is_value() {
            return Err(diagnostic(text, source.start, "Expected bare key"));
        }
    }
    Ok((table, span.start))
}

// Zig's declaration grammar accepts only one-line arrays and basic quoted
// strings, with a smaller set of escapes than general TOML.
fn check_literal(text: &str, value: &toml_edit::Value) -> Result<()> {
    let raw = &text[value.span().context("Expected MCP value")?];
    ensure!(!raw.contains('\n'), "MCP values must fit on one line");
    if value.is_str() {
        ensure!(
            raw.starts_with('"') && !raw.starts_with("\"\"\""),
            "Expected double-quoted string"
        );
        let mut bytes = raw.bytes();
        while let Some(b) = bytes.next() {
            if b == b'\\' {
                ensure!(
                    matches!(bytes.next(), Some(b'"' | b'\\' | b'n')),
                    "Unsupported string escape"
                );
            }
        }
    } else if let Some(array) = value.as_array() {
        for element in array {
            ensure!(element.is_str(), "Expected string");
            check_literal(text, element)?;
        }
    }
    Ok(())
}

pub(super) fn load(doc: &Source<'_>, file: &mut FileConfig) -> Result<()> {
    let text: &str = doc.raw();
    if let Some(item) = doc.as_table().get("MCP") {
        let (switches, offset) = check_table(doc, item, "MCP")?;
        for (id, value) in switches {
            let enabled = value.as_bool().ok_or_else(|| {
                diagnostic(
                    text,
                    value.span().map_or(offset, |s| s.start),
                    "Enablement must be a boolean",
                )
            })?;
            file.mcp.insert(id.into(), enabled);
        }
    }
    let Some(item) = doc.as_table().get("mcp") else {
        return Ok(());
    };
    let definitions = item
        .as_table()
        .filter(|t| t.is_implicit())
        .context("Expected [mcp.id] sections")?;
    for (id, item) in definitions {
        let (table, offset) = check_table(doc, item, &format!("mcp.{id}"))?;
        endpoint_id(id).map_err(|_| diagnostic(text, offset, "Invalid MCP server id"))?;
        let mut server = crate::extensions::Server {
            id: id.into(),
            enabled: file.mcp.get(id) == Some(&true),
            ..Default::default()
        };
        for (key, value) in table {
            let literal = value.as_value().context("Expected MCP value")?;
            check_literal(text, literal)
                .and_then(|_| server.set_config_field(key, literal))
                .map_err(|e| diagnostic(text, value.span().map_or(offset, |s| s.start), e))?;
        }
        if server.url.is_some() && (table.contains_key("args") || table.contains_key("env")) {
            return Err(diagnostic(text, offset, "args and env require command"));
        }
        server
            .validate_transport()
            .map_err(|e| diagnostic(text, offset, e))?;
        file.mcp_servers.push(server);
    }
    Ok(())
}
