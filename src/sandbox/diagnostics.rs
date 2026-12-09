//! Source excerpts are masked as complete lines before any UTF-8 clipping.
use super::redaction::{Location, Text, mask_at};
use unicode_width::UnicodeWidthStr;

pub(super) fn source_context(mut message: String, code: &str) -> String {
    let syntax = message.starts_with("SyntaxError:");
    let Some((_, location)) = message.split_once("<run>:") else {
        return message;
    };
    let mut fields = location.split([':', '\r', '\n', ' ', ')']);
    let Some(line) = fields
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
    else {
        return message;
    };
    let column = fields
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    // The QuickJS parser counts CRLF as one separator.
    let normalized = code.replace("\r\n", "\n");
    let Some(raw) = normalized
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .nth(line - 1)
    else {
        return message;
    };
    let mut point = Location {
        byte: column.saturating_sub(1).min(raw.len()),
        exact: column > 0 && column - 1 <= raw.len() && raw.is_char_boundary(column - 1),
    };
    let source = mask_at(raw, Text::Rendered, &mut point);
    let first = source.ceil_char_boundary(point.byte.saturating_sub(80));
    let last = source.floor_char_boundary((first + 200).min(source.len()));
    let excerpt = &source[first..last];
    let left = if first > 0 { "…" } else { "" };
    let right = if last < source.len() { "…" } else { "" };
    let label = format!("source line {line}: ");
    message.push_str(&format!("\n{label}{left}{excerpt}{right}"));
    if syntax
        && point.exact
        && (first..=last).contains(&point.byte)
        && source.is_char_boundary(point.byte)
        && !excerpt.chars().any(char::is_control)
    {
        let (prefix, suffix) = excerpt.split_at(point.byte - first);
        if prefix.width() + suffix.width() == excerpt.width() {
            message.push_str(&format!(
                "\n{}^",
                " ".repeat(label.len() + left.width() + prefix.width())
            ));
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_location_and_masks_before_clipping() {
        let token = format!("ghp_{}", "a".repeat(36));
        let code = format!("{} {token} after", "x".repeat(190));
        let message = String::from("TypeError: bad\n<run>:1:5");
        let result = source_context(message.clone(), &code);
        assert!(result.starts_with(&message));
        assert!(result.ends_with(" [REDACTED…"));
        assert!(!result.contains(&token[..12]));
        assert!(!result.contains(&token[token.len() - 12..]));
        for location in ["<run>:0:2", "<run>:99:2", "<run>:invalid:2", "none"] {
            let error = format!("TypeError: bad\n{location}");
            assert_eq!(source_context(error.clone(), "const x=1"), error);
        }
    }

    #[test]
    fn clips_utf8_and_places_a_parser_caret() {
        let code = format!("const ok=1;\r\n/*{}*/ const broken = ;", "你".repeat(100));
        let line = code.lines().nth(1).unwrap();
        let column = line.rfind(';').unwrap() + 1;
        let result = source_context(
            format!("SyntaxError: unexpected token\n<run>:2:{column}"),
            &code,
        );
        let mut lines = result.lines().rev();
        let caret = lines.next().unwrap();
        let excerpt = lines.next().unwrap();
        assert!(excerpt.starts_with("source line 2: …"));
        assert!(excerpt.ends_with("const broken = ;"));
        assert_eq!(caret.len() - 1, excerpt[..excerpt.len() - 1].width());
        assert!(caret.ends_with('^'));
        assert!(excerpt.len() <= "source line 2: …".len() + 200);
    }
}
