//! Offline, best-effort readable Markdown. Not an HTML sanitizer or a browser.
use std::borrow::Cow;
use url::Url;

const MAX_BODY: usize = 5 * 1024 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const MAX_DEPTH: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub enum RenderError {
    ResponseTooLarge,
    BinaryContent,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Markdown {
    pub text: String,
    pub truncated: bool,
}

/// Render an already decompressed HTML body (at most 5 MiB). Use the final
/// response URL as the base. Output is capped at 1 MiB without a suffix.
pub fn to_markdown(body: &[u8], base: &Url) -> Result<Markdown, RenderError> {
    if body.len() > MAX_BODY {
        return Err(RenderError::ResponseTooLarge);
    }
    if body[..body.len().min(4096)].contains(&0) {
        return Err(RenderError::BinaryContent);
    }
    let html = std::str::from_utf8(body).map_err(|_| RenderError::BinaryContent)?;
    let (content, title) = select(html);
    let mut c = Converter::default();
    let mut truncated = false;
    // Leave room for blank-line compaction, but bound expansion from lists
    // and repeated relative links even if the final text would be short.
    let mut head = false;
    for token in Tokens(content) {
        if let Token::Tag { name, closing, .. } = &token
            && name == "head"
        {
            head = !closing;
        }
        if head {
            continue;
        }
        if c.out.len() >= 2 * MAX_TEXT {
            truncated = true;
            break;
        }
        match token {
            Token::Text(raw) => c.text(raw),
            Token::Tag {
                name,
                closing: true,
                ..
            } => c.close(&name, base),
            Token::Tag {
                name, attrs, rest, ..
            } => c.open(&name, attrs, rest),
        }
    }

    let mut text = String::new();
    let mut blank = false;
    for line in c.out.split('\n') {
        let line = line.trim_end_matches([' ', '\t']);
        if line.is_empty() || line == ">" {
            blank = true;
            continue;
        }
        if !text.is_empty() {
            text.push_str(if blank { "\n\n" } else { "\n" });
        }
        blank = false;
        text.push_str(line);
    }
    if let Some(title) = title
        && !text.lines().any(|line| line.starts_with("# "))
    {
        let sep = if text.is_empty() { "" } else { "\n\n" };
        text.insert_str(0, &format!("# {}{sep}", decode(title)));
    }
    if text.len() > MAX_TEXT {
        truncated = true;
        text.truncate(text.floor_char_boundary(MAX_TEXT));
    }
    Ok(Markdown { text, truncated })
}

enum Token<'a> {
    Text(&'a str),
    Tag {
        source: &'a str,
        name: String,
        closing: bool,
        attrs: &'a str,
        rest: &'a str,
    },
}

struct Tokens<'a>(&'a str);

fn tag_end(s: &str) -> usize {
    let mut quote = None;
    for (i, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if q == b => quote = None,
            None if matches!(b, b'"' | b'\'') => quote = Some(b),
            None if b == b'>' => return i,
            _ => {}
        }
    }
    s.len()
}

fn closing_tag(s: &str, name: &str) -> Option<usize> {
    s.match_indices("</").find_map(|(i, _)| {
        let tail = &s[i + 2..];
        (tail.get(..name.len())?.eq_ignore_ascii_case(name)
            && tail
                .as_bytes()
                .get(name.len())
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/')))
        .then_some(i)
    })
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Token<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        while !self.0.is_empty() {
            let s = self.0;
            let Some(after) = s.strip_prefix('<') else {
                let (text, rest) = s.split_at(s.find('<').unwrap_or(s.len()));
                self.0 = rest;
                return Some(Token::Text(text));
            };
            if let Some(comment) = after.strip_prefix("!--") {
                self.0 = comment.split_once("-->").map_or("", |(_, rest)| rest);
                continue;
            }
            if after.starts_with(['!', '?']) {
                self.0 = after.split_once('>').map_or("", |(_, rest)| rest);
                continue;
            }
            let closing = after.starts_with('/');
            let tag = after.strip_prefix('/').unwrap_or(after);
            let len = tag
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
                .count();
            if len == 0 {
                self.0 = after;
                return Some(Token::Text("<"));
            }
            let name = tag[..len].to_ascii_lowercase();
            let tail = &tag[len..];
            let end = tag_end(tail);
            let attrs = &tail[..end];
            let rest = tail.get(end + 1..).unwrap_or("");
            self.0 = rest;
            if !closing
                && matches!(
                    name.as_str(),
                    "script"
                        | "style"
                        | "noscript"
                        | "template"
                        | "svg"
                        | "canvas"
                        | "iframe"
                        | "object"
                        | "title"
                        | "nav"
                        | "aside"
                        | "form"
                        | "select"
                        | "dialog"
                        | "button"
                )
            {
                if attrs.ends_with('/') {
                    continue;
                }
                let close = closing_tag(rest, &name);
                self.0 = close
                    .and_then(|i| rest[i..].split_once('>'))
                    .map_or("", |(_, tail)| tail);
                if name != "title" || close.is_none() {
                    continue;
                }
            }
            return Some(Token::Tag {
                source: s,
                name,
                closing,
                attrs,
                rest,
            });
        }
        None
    }
}

// Use the same scanner for selection so comments and script strings cannot
// manufacture a main element. As in the reference, span first open to last close.
fn select(html: &str) -> (&str, Option<&str>) {
    let mut title = None;
    let mut main = None;
    let mut article = None;
    let mut head = false;
    for token in Tokens(html) {
        let Token::Tag {
            source,
            name,
            closing,
            rest,
            ..
        } = token
        else {
            continue;
        };
        if name == "title"
            && !closing
            && title.is_none()
            && let Some(end) = closing_tag(rest, "title")
        {
            title = Some(rest[..end].trim()).filter(|s| !s.is_empty());
        }
        if name == "head" {
            head = !closing;
        }
        if head {
            continue;
        }
        let range = match name.as_str() {
            "main" => &mut main,
            "article" => &mut article,
            _ => continue,
        };
        if closing {
            if let Some((_, end)) = range {
                // The tag may contain whitespace or attributes.
                *end = html.len() - source.len();
            }
        } else {
            range.get_or_insert((html.len() - rest.len(), html.len()));
        }
    }
    let (start, end) = main.or(article).unwrap_or((0, html.len()));
    (&html[start..end], title)
}

fn attr<'a>(mut attrs: &'a str, name: &str) -> Option<&'a str> {
    while !attrs.is_empty() {
        attrs = attrs.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        let end = attrs
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | '/'))
            .unwrap_or(attrs.len());
        let key = &attrs[..end];
        attrs = attrs[end..].trim_ascii_start();
        let Some(tail) = attrs.strip_prefix('=') else {
            continue;
        };
        attrs = tail.trim_ascii_start();
        let value;
        if attrs.starts_with(['"', '\'']) {
            let q = attrs.as_bytes()[0] as char;
            (value, attrs) = attrs[1..].split_once(q).unwrap_or((&attrs[1..], ""));
        } else {
            (value, attrs) = attrs
                .split_once(|c: char| c.is_ascii_whitespace())
                .unwrap_or((attrs, ""));
        }
        if key.eq_ignore_ascii_case(name) {
            return Some(value.trim_ascii());
        }
    }
    None
}

fn language(attrs: &str) -> Option<&str> {
    attr(attrs, "class")?
        .split_ascii_whitespace()
        .find_map(|word| {
            word.strip_prefix("language-")
                .or_else(|| word.strip_prefix("lang-"))
        })
}

fn decode(raw: &str) -> Cow<'_, str> {
    if !raw.contains('&') {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some((before, tail)) = rest.split_once('&') {
        out.push_str(before);
        rest = tail;
        if let Some(end) = tail.as_bytes().iter().take(10).position(|&b| b == b';')
            && let Some(ch) = entity(&tail[..end])
        {
            if let Some(ch) = ch {
                out.push(ch);
            }
            rest = &tail[end + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn entity(name: &str) -> Option<Option<char>> {
    Some(Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "times" => '×',
        "middot" => '·',
        "bull" => '•',
        "rarr" => '→',
        "larr" => '←',
        "laquo" => '«',
        "raquo" => '»',
        "zwj" | "zwnj" => return Some(None),
        _ => {
            let digits = name.strip_prefix('#')?;
            let cp = if let Some(hex) = digits.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                digits.parse().ok()?
            };
            char::from_u32(cp)?
        }
    }))
}

#[derive(Default)]
struct Converter<'a> {
    out: String,
    space: bool,
    pre: usize,
    quote: usize,
    lists: Vec<Option<usize>>,
    extra_lists: usize,
    marks: Vec<(usize, &'static str)>,
    extra_marks: usize,
    link: Option<(usize, &'a str)>,
    cells: usize,
    rows: usize,
}

impl<'a> Converter<'a> {
    fn separate(&mut self) {
        if self.space && !self.out.is_empty() && !self.out.ends_with([' ', '\n', '[', '(']) {
            self.out.push(' ');
        }
        self.space = false;
    }

    fn text(&mut self, raw: &str) {
        let text = decode(raw);
        if self.pre > 0 {
            self.out.push_str(&text);
            return;
        }
        for ch in text.chars() {
            if ch.is_ascii_whitespace() {
                self.space = true;
            } else {
                if self.space {
                    self.separate();
                }
                self.out.push(ch);
            }
        }
    }

    fn block(&mut self, lines: usize) {
        self.space = false;
        if self.pre > 0 {
            return;
        }
        self.out
            .truncate(self.out.trim_end_matches([' ', '>']).len());
        if self.out.is_empty() {
            return;
        }
        if !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        if lines == 2 && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
        if self.quote > 0 {
            self.out.push_str("> ");
        }
    }

    fn paragraph(&mut self) {
        self.block(if self.lists.is_empty() { 2 } else { 1 });
    }

    fn open(&mut self, name: &str, attrs: &'a str, rest: &str) {
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block(2);
                self.out
                    .push_str(&"######"[..(name.as_bytes()[1] - b'0') as usize]);
                self.out.push(' ');
            }
            "p" | "div" | "section" | "header" | "footer" | "figure" | "dl" | "table" => {
                self.paragraph();
                if name == "table" {
                    self.rows = 0;
                }
            }
            "br" => {
                self.out.truncate(self.out.trim_end_matches(' ').len());
                self.out.push('\n');
                self.space = false;
                if self.quote > 0 {
                    self.out.push_str("> ");
                }
            }
            "hr" => {
                self.block(2);
                self.out.push_str("---");
                self.block(2);
            }
            "ul" | "ol" => {
                self.paragraph();
                if self.lists.len() < MAX_DEPTH {
                    self.lists.push((name == "ol").then_some(0));
                } else {
                    self.extra_lists += 1;
                }
            }
            "li" => {
                self.block(1);
                for _ in 1..self.lists.len() {
                    self.out.push_str("  ");
                }
                if let Some(Some(n)) = self.lists.last_mut() {
                    *n += 1;
                    self.out.push_str(&format!("{n}. "));
                } else {
                    self.out.push_str("- ");
                }
            }
            "dt" => self.block(1),
            "dd" => {
                self.block(1);
                self.out.push_str(": ");
            }
            "blockquote" => {
                self.block(2);
                self.quote += 1;
                self.out.push_str("> ");
            }
            "pre" => {
                self.block(2);
                let lang = language(attrs)
                    .or_else(|| {
                        let code = rest.trim_ascii_start();
                        if !code.get(..5)?.eq_ignore_ascii_case("<code") {
                            return None;
                        }
                        language(code[5..].split_once('>')?.0)
                    })
                    .unwrap_or("");
                self.out.push_str("```");
                self.out.push_str(lang);
                self.out.push('\n');
                self.pre += 1;
            }
            "code" if self.pre == 0 => {
                self.separate();
                self.out.push('`');
            }
            "strong" | "b" | "em" | "i" => {
                if self.marks.len() == MAX_DEPTH {
                    self.extra_marks += 1;
                    return;
                }
                self.separate();
                let mark = if matches!(name, "strong" | "b") {
                    "**"
                } else {
                    "_"
                };
                self.marks.push((self.out.len(), mark));
                self.out.push_str(mark);
            }
            "a" => {
                if let Some(href) = attr(attrs, "href")
                    && !href.is_empty()
                    && href.len() <= 300
                    && !href.starts_with('#')
                    && self.link.is_none()
                {
                    self.separate();
                    self.link = Some((self.out.len(), href));
                    self.out.push('[');
                }
            }
            "img" => {
                if let Some(alt) = attr(attrs, "alt")
                    && !alt.is_empty()
                {
                    self.separate();
                    self.out.push_str("[image: ");
                    self.out.push_str(&decode(alt));
                    self.out.push(']');
                }
            }
            "tr" => {
                self.block(1);
                self.cells = 0;
                self.out.push('|');
            }
            "td" | "th" => {
                self.cells += 1;
                self.space = false;
                self.out.push(' ');
            }
            _ => {}
        }
    }

    fn close(&mut self, name: &str, base: &Url) {
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "table" | "dl" => self.paragraph(),
            "div" | "section" | "li" | "dd" | "figure" => self.block(1),
            "ul" | "ol" => {
                if self.extra_lists > 0 {
                    self.extra_lists -= 1;
                } else {
                    self.lists.pop();
                }
                self.paragraph();
            }
            "blockquote" => {
                self.quote = self.quote.saturating_sub(1);
                self.block(2);
            }
            "pre" if self.pre > 0 => {
                self.pre -= 1;
                if !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
                self.out.push_str("```");
                self.block(2);
            }
            "code" if self.pre == 0 => self.out.push('`'),
            "strong" | "b" | "em" | "i" => {
                if self.extra_marks > 0 {
                    self.extra_marks -= 1;
                    return;
                }
                let Some((start, mark)) = self.marks.pop() else {
                    return;
                };
                let Some(inner) = self.out.get(start..).and_then(|s| s.strip_prefix(mark)) else {
                    return;
                };
                if inner.trim().is_empty() || inner.contains('\n') {
                    self.out.replace_range(start..start + mark.len(), "");
                    if let Some((pos, _)) = &mut self.link
                        && *pos > start
                    {
                        *pos -= mark.len();
                    }
                } else {
                    self.out.push_str(mark);
                }
            }
            "a" => self.close_link(base),
            "td" | "th" => self.out.push_str(" |"),
            "tr" => {
                self.rows += 1;
                if self.rows == 1 && self.cells > 0 {
                    self.out.push_str("\n|");
                    for _ in 0..self.cells {
                        self.out.push_str(" --- |");
                    }
                }
            }
            _ => {}
        }
    }

    fn close_link(&mut self, base: &Url) {
        let Some((start, raw)) = self.link.take() else {
            return;
        };
        if self.out[start + 1..].trim().is_empty() {
            self.out.truncate(start);
            return;
        }
        let href = decode(raw);
        // Don't repeatedly copy an arbitrarily large caller-supplied base.
        let url = if base.as_str().len() <= 8192 {
            base.join(&href)
        } else {
            Url::parse(&href)
        };
        if let Ok(url) = url
            && url.scheme() != "javascript"
            && !href.starts_with('#')
        {
            self.out.push_str("](");
            self.out.push_str(url.as_str());
            self.out.push(')');
        } else {
            self.out.remove(start);
            for (pos, _) in &mut self.marks {
                if *pos > start {
                    *pos -= 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://ziglang.org/documentation/master/index.html").unwrap()
    }

    fn render(html: &str) -> String {
        let result = to_markdown(html.as_bytes(), &base()).unwrap();
        assert!(!result.truncated);
        result.text
    }

    // src/tools/html.zig at 87d4578a
    #[test]
    fn keeps_structure_and_drops_page_chrome() {
        let html = r#"<html><head><title>T</title><style>body{}</style></head><body>
<nav><a href="/">Home</a></nav>
<h1>Title</h1>
<p>Some <b>bold</b> and <em>em</em>
   text with <code>code</code>.</p>
<script>if (a < b) alert("x")</script>
<ul><li>one</li><li>two <a href="/learn/">link</a><ol><li>nested</li></ol></li></ul>
<pre><code class="language-zig">const x = 1;
if (a &lt; b) {}
</code></pre>
<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>
<form><input name="q"><button>Go</button></form>
</body></html>"#;
        assert_eq!(
            render(html),
            "# Title

Some **bold** and _em_ text with `code`.

- one
- two [link](https://ziglang.org/learn/)
  1. nested

```zig
const x = 1;
if (a < b) {}
```

| A | B |
| --- | --- |
| 1 | 2 |"
        );
    }

    #[test]
    fn main_links_and_entities() {
        assert_eq!(
            render(
                r##"<header>Site</header><main><p>Fish &amp;amp; chips &mdash;
<a href="std.html">rel</a> <a href="https://x.dev/a">abs</a> <a href="//cdn.dev/x">proto</a>
<a href="#top"></a> 中文 &#233;</p></main><footer>F</footer>"##
            ),
            "Fish &amp; chips — [rel](https://ziglang.org/documentation/master/std.html) [abs](https://x.dev/a) [proto](https://cdn.dev/x) 中文 é"
        );
        assert_eq!(
            render(r#"<title>Page</title><p>a < b, <img src=x.png alt="chart"></p><!-- note -->"#),
            "# Page\n\na < b, [image: chart]"
        );
        assert_eq!(
            render("<p>x<b><table><tr><td>a</td></tr></table></b>y<i> </i></p>"),
            "x\n\n| a |\n| --- |\n\ny"
        );
    }

    #[test]
    fn session_page_fixture() {
        let body = b"<!doctype html><nav>menu</nav><h1>Mock page</h1><p>Accept: text/markdown, text/plain;q=0.9</p>";
        let page = to_markdown(body, &base()).unwrap();
        assert!(
            page.text
                .starts_with("# Mock page\n\nAccept: text/markdown")
        );
        assert!(!page.text.contains("menu"));
        assert!(!page.truncated);
    }

    #[test]
    fn selects_visible_main_then_article() {
        assert_eq!(
            render(
                "<article>Before</article><MAIN id='a>b'><h2>Here</h2><aside>menu</aside><button>Go</button></MAIN>After"
            ),
            "## Here"
        );
        assert_eq!(
            render(
                "<head><title>A &amp; B</title></head><!--<main>--><script>'<main>fake</main>'</script>outside<ARTICLE>中文&nbsp;&#x1F680; &unknown; &#xD800;</ARTICLE>after"
            ),
            "# A & B\n\n中文 🚀 &unknown; &#xD800;"
        );
    }

    #[test]
    fn link_attributes_and_limits() {
        assert_eq!(
            render(
                "<A disabled HREF='../api?q=1&amp;v=2'>Docs</A> <a href=mailto:x@y.test>mail</a> <a href=#top>top</a> <a href='JavaScript:foo'>label</a><a href=empty></a>"
            ),
            "[Docs](https://ziglang.org/documentation/api?q=1&v=2) [mail](mailto:x@y.test) top label"
        );
        assert_eq!(
            render(&format!("<a href='{}'>plain</a>", "a".repeat(301))),
            "plain"
        );
        assert_eq!(
            to_markdown(
                b"<h1>Hi</h1><a href=b>next</a>",
                &Url::parse("https://x.dev/a").unwrap()
            )
            .unwrap()
            .text,
            "# Hi\n\n[next](https://x.dev/b)"
        );
    }

    #[test]
    fn malformed_and_unclosed_markup() {
        assert_eq!(
            render("ignored<main><p>π < 3 </p>最后<!--"),
            "π < 3\n\n最后"
        );
        assert_eq!(render("</ol></b>ok<script>unclosed"), "ok");
        assert_eq!(
            render("<b>x<br><a href=/a>猫</b></a>"),
            "x\n[猫](https://ziglang.org/a)"
        );
        assert_eq!(render("hi<q title='unterminated>hidden"), "hi");
    }

    #[test]
    fn binary_and_body_boundaries() {
        for bytes in [b"PNG\0\x01".as_slice(), b"bad\xff"] {
            assert_eq!(to_markdown(bytes, &base()), Err(RenderError::BinaryContent));
        }
        let mut input = vec![b' '; MAX_BODY];
        assert_eq!(
            to_markdown(&input, &base()).unwrap(),
            Markdown {
                text: String::new(),
                truncated: false
            }
        );
        input.push(b'x');
        assert_eq!(
            to_markdown(&input, &base()),
            Err(RenderError::ResponseTooLarge)
        );
    }

    #[test]
    fn cap_is_after_render_and_never_splits_utf8() {
        let exact = "x".repeat(MAX_TEXT);
        assert_eq!(render(&format!("<p>{exact}</p>")), exact);
        let result = to_markdown(format!("{exact}more").as_bytes(), &base()).unwrap();
        assert!(result.truncated);
        assert_eq!(result.text, exact);
        let short = &exact[..MAX_TEXT - 1];
        let result = to_markdown(format!("{short}中文").as_bytes(), &base()).unwrap();
        assert!(result.truncated);
        assert_eq!(result.text, short);
    }

    #[test]
    fn bounds_expansion_and_nesting() {
        let html = "<ul>".repeat(10_000) + &"<li>item</li>".repeat(20_000);
        let result = to_markdown(html.as_bytes(), &base()).unwrap();
        assert!(result.truncated);
        assert_eq!(result.text.len(), MAX_TEXT);
        assert!(
            result
                .text
                .starts_with(&format!("{}- item", "  ".repeat(MAX_DEPTH - 1)))
        );
    }
}
