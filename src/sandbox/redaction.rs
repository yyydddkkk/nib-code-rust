//! Accidental disclosure protection for presentation; not a security boundary.
use std::borrow::Cow;

#[derive(Clone, Copy)]
pub(crate) enum Text {
    Plain,
    Rendered,
}

fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn credential(token: &[u8]) -> bool {
    for prefix in [b"ghp_", b"gho_", b"ghu_", b"ghs_"] {
        if let Some(suffix) = token.strip_prefix(prefix.as_slice()) {
            return suffix.len() == 36 && suffix.iter().all(u8::is_ascii_alphanumeric);
        }
    }
    [b"sk-proj-".as_slice(), b"sk-svcacct-".as_slice()]
        .iter()
        .any(|prefix| token.strip_prefix(*prefix).is_some_and(|s| s.len() >= 24))
}

fn escape_len(bytes: &[u8]) -> usize {
    match bytes.get(1) {
        Some(b'u')
            if bytes
                .get(2..6)
                .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit)) =>
        {
            6
        }
        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => 2,
        _ => 1,
    }
}

/// Match complete ASCII-token runs, respecting rendered JSON escape boundaries.
/// Operate on whole entries before any capture or display clipping.
pub(crate) fn mask(text: &str, mode: Text) -> Cow<'_, str> {
    mask_inner(text, mode, None)
}

pub(super) struct Location {
    pub byte: usize,
    pub exact: bool,
}

pub(super) fn mask_at<'a>(text: &'a str, mode: Text, point: &mut Location) -> Cow<'a, str> {
    mask_inner(text, mode, Some(point))
}

fn mask_inner<'a>(text: &'a str, mode: Text, mut point: Option<&mut Location>) -> Cow<'a, str> {
    let original = point.as_ref().map(|p| p.byte);
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut copied = 0;
    let mut quoted = false;
    let mut out = String::new();
    while start < bytes.len() {
        let b = bytes[start];
        if !token_byte(b) {
            if matches!(mode, Text::Rendered) {
                if quoted && b == b'\\' {
                    start += escape_len(&bytes[start..]);
                    continue;
                }
                if b == b'"' {
                    quoted = !quoted;
                }
            }
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < bytes.len() && token_byte(bytes[end]) {
            end += 1;
        }
        if matches!(b, b'g' | b's') && credential(&bytes[start..end]) {
            out.push_str(&text[copied..start]);
            if let (Some(point), Some(original)) = (point.as_deref_mut(), original) {
                if original >= end {
                    point.byte = point.byte - (end - start) + "[REDACTED]".len();
                } else if original >= start {
                    point.byte = out.len();
                    point.exact = false;
                }
            }
            out.push_str("[REDACTED]");
            copied = end;
        }
        start = end;
    }
    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[copied..]);
        Cow::Owned(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn families_and_exact_boundaries() {
        let suffix = "0123456789abcdeFGHIJKLMNOPQRSTUVWXYZ";
        let github = format!("ghp_{suffix}");
        let openai = "sk-proj-abcd_efgh-ijkl_mnop-qrst_UVWXYZ";
        let input = format!(
            "界{github};(gho_{suffix})\r\nghu_{suffix},ghs_{suffix}.{openai}:sk-svcacct-{}",
            &openai[8..]
        );
        assert_eq!(
            mask(&input, Text::Plain),
            "界[REDACTED];([REDACTED])\r\n[REDACTED],[REDACTED].[REDACTED]:[REDACTED]"
        );
        for text in [
            format!("x{github}"),
            format!("{github}x"),
            format!("{github}-tail"),
            format!("_{openai}"),
            format!("ghp_{}", &suffix[1..]),
            format!("ghp_{}_", &suffix[1..]),
            format!("ghr_{suffix}"),
            "sk-proj-short".into(),
            format!("sk-{suffix}"),
            format!("Bearer {suffix}"),
            format!("password={suffix}"),
        ] {
            assert!(
                matches!(mask(&text, Text::Plain), Cow::Borrowed(_)),
                "{text}"
            );
        }
    }

    #[test]
    fn rendered_escapes_are_boundaries_but_plain_escapes_are_not() {
        let github = format!("ghp_{}", "a".repeat(36));
        let openai = format!("sk-proj-{}", "b".repeat(24));
        let input = format!("{{\"{github}\":\"\\n{openai}\\t\\u0000{github}\\\"!\"}}");
        assert_eq!(
            mask(&input, Text::Rendered),
            "{\"[REDACTED]\":\"\\n[REDACTED]\\t\\u0000[REDACTED]\\\"!\"}"
        );
        assert!(matches!(
            mask(&format!("\\n{github}"), Text::Plain),
            Cow::Borrowed(_)
        ));
    }
}
