//! Offline web search wire contract. No transport, configuration or workspace access.
use serde::Serialize;
use serde_json::{Value, json};

pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Optional Session-owned binding. The sandbox has no provider settings or keys.
pub trait SearchCapability: Send + Sync {
    fn search(&self, args: Value, cancel: &std::sync::atomic::AtomicBool) -> anyhow::Result<Value>;
}

#[derive(Debug)]
enum Route {
    Responses,
    Anthropic,
    DeepSeek,
}

#[derive(Debug)]
pub struct Request {
    pub path: &'static str,
    pub body: Value,
    route: Route,
    count: usize,
}

/// Argument errors reject the call; provider unavailability is a normal tool result.
#[derive(Debug, PartialEq)]
pub enum PrepareError {
    Arguments(String),
    Unavailable(Value),
}

fn failure(message: &str) -> Value {
    json!({"ok":false,"error":message})
}

/// Paths are suffixes for the configured base URL with trailing slashes removed.
pub fn prepare(provider: Option<&str>, args: &Value) -> Result<Request, PrepareError> {
    use PrepareError::{Arguments, Unavailable};
    let invalid = || Arguments("expected { query: string, count?: number }".into());
    let query = args["query"].as_str().ok_or_else(invalid)?;
    let count = match args.get("count") {
        None => 10,
        Some(n) => n.as_i64().ok_or_else(invalid)?,
    };
    if query.trim_matches([' ', '\t', '\r', '\n']).is_empty() {
        return Err(Arguments("query must not be empty".into()));
    }
    if !(1..=50).contains(&count) {
        return Err(Arguments("count must be between 1 and 50".into()));
    }
    let (route, path, body) = match provider {
        Some(name @ ("codex" | "openai")) => (
            Route::Responses,
            if name == "codex" {
                "/codex/responses"
            } else {
                "/responses"
            },
            json!({
                "model":"gpt-6-luna",
                "instructions":"Search the web and answer concisely, citing sources.",
                "input":[{"role":"user","content":[{"type":"input_text","text":query}]}],
                "tools":[{"type":"web_search","search_context_size":"high"}],
                "tool_choice":"required","include":["web_search_call.action.sources"],
                "store":false,"stream":true
            }),
        ),
        Some("anthropic") => (
            Route::Anthropic,
            "/v1/messages",
            json!({
                "model":"claude-haiku-5-5","max_tokens":4096,
                "messages":[{"role":"user","content":query}],
                "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":5}]
            }),
        ),
        Some("deepseek") => {
            let chars = query.chars().count();
            if chars > 128 {
                return Err(Arguments(format!(
                    "query is {chars} characters; DeepSeek search accepts at most 128"
                )));
            }
            (
                Route::DeepSeek,
                "/v1/tools/search",
                json!({"query":query,"count":count}),
            )
        }
        Some(name) => {
            return Err(Unavailable(failure(&format!(
                "web search is not available for provider {name}"
            ))));
        }
        None => {
            return Err(Unavailable(failure(
                "web search needs a configured provider",
            )));
        }
    };
    Ok(Request {
        route,
        path,
        body,
        count: count as usize,
    })
}

impl Request {
    /// Use normalize instead for HTTP errors and non-Responses providers.
    pub fn responses_stream(&self, status: u16) -> Option<ResponsesStream> {
        (matches!(self.route, Route::Responses) && (200..300).contains(&status)).then(|| {
            ResponsesStream {
                remaining: Some(MAX_RESPONSE_BYTES),
                count: self.count,
                line: Vec::new(),
                data: Vec::new(),
                collector: Collector::default(),
                sources: Vec::new(),
            }
        })
    }

    /// Normalize one complete HTTP reply, including provider errors, to a tool value.
    pub fn normalize(&self, status: u16, body: &[u8]) -> Value {
        if let Some(mut stream) = self.responses_stream(status) {
            let _ = stream.feed(body);
            return stream.finish();
        }
        if body.len() > MAX_RESPONSE_BYTES {
            return failure("ResponseTooLarge");
        }
        if !(200..300).contains(&status) {
            let text = String::from_utf8_lossy(body);
            return failure(&format!(
                "HTTP {status}: {}",
                &text[..text.floor_char_boundary(300)]
            ));
        }
        let root: Value = match serde_json::from_slice(body) {
            Ok(root) => root,
            Err(e) if e.is_eof() => {
                return failure("invalid search response: UnexpectedEndOfInput");
            }
            Err(_) => return failure("invalid search response: SyntaxError"),
        };
        match self.route {
            Route::Anthropic => anthropic(&root, self.count),
            Route::DeepSeek => {
                // Unlike model searches, the direct API preserves duplicate hits.
                let results: Vec<_> = items(&root["results"])
                    .iter()
                    .filter_map(|hit| {
                        let mut item = Item::new(hit)?;
                        item.date = hit["date"].as_str().map(str::to_owned);
                        item.summary = hit["summary"]
                            .as_str()
                            .or_else(|| hit["snippet"].as_str())
                            .unwrap_or_default()
                            .into();
                        Some(item)
                    })
                    .take(self.count)
                    .collect();
                json!({"ok":true,"results":results})
            }
            Route::Responses => unreachable!(),
        }
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

#[derive(Serialize)]
struct Item {
    title: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    summary: String,
}

impl Item {
    fn new(hit: &Value) -> Option<Self> {
        let url = hit["url"].as_str()?;
        Some(Self {
            title: hit["title"].as_str().unwrap_or(url).into(),
            url: url.into(),
            date: None,
            summary: String::new(),
        })
    }
}

fn insert(results: &mut Vec<Item>, item: Item, count: usize) {
    if let Some(seen) = results.iter_mut().find(|seen| seen.url == item.url) {
        if seen.date.is_none() {
            seen.date = item.date;
        }
        if seen.summary.is_empty() {
            seen.summary = item.summary;
        }
    } else if results.len() < count {
        results.push(item);
    }
}

#[derive(Default)]
struct Collector {
    searched: bool,
    answer: String,
    results: Vec<Item>,
    error: Option<String>,
}

impl Collector {
    fn finish(self) -> Value {
        if let Some(error) = self.error {
            return failure(&error);
        }
        if !self.searched {
            return failure("model answered without searching");
        }
        let mut value = json!({"ok":true,"results":self.results});
        if !self.answer.is_empty() {
            value["answer"] = Value::String(self.answer);
        }
        value
    }
}

fn anthropic(root: &Value, count: usize) -> Value {
    if root["type"] == "error" {
        return failure(
            root["error"]["message"]
                .as_str()
                .unwrap_or("search request failed"),
        );
    }
    let mut c = Collector::default();
    let blocks = items(&root["content"]);
    // Collect citations first, so even a late source beyond the cap can fill a date.
    for block in blocks {
        if block["type"] == "text" {
            c.answer
                .push_str(block["text"].as_str().unwrap_or_default());
            for cite in items(&block["citations"]) {
                if let Some(mut item) = Item::new(cite) {
                    item.summary = cite["cited_text"].as_str().unwrap_or_default().into();
                    insert(&mut c.results, item, count);
                }
            }
        }
    }
    for block in blocks {
        if block["type"] == "server_tool_use" {
            c.searched = true;
        }
        if block["type"] != "web_search_tool_result" {
            continue;
        }
        c.searched = true;
        let content = &block["content"];
        if content.is_object() {
            return failure(&format!(
                "web search failed: {}",
                content["error_code"].as_str().unwrap_or("unknown")
            ));
        }
        for hit in items(content) {
            if let Some(mut item) = Item::new(hit) {
                item.date = hit["page_age"].as_str().map(str::to_owned);
                insert(&mut c.results, item, count);
            }
        }
    }
    c.finish()
}

/// Incremental normalizer for a successful Responses HTTP body.
pub struct ResponsesStream {
    remaining: Option<usize>,
    count: usize,
    line: Vec<u8>,
    data: Vec<u8>,
    collector: Collector,
    // Sources have no enrichment fields: the first count unique URLs suffice.
    sources: Vec<Item>,
}

impl ResponsesStream {
    /// Feed raw bytes, including SSE framing. Stop reading on false: the cumulative
    /// limit was exceeded and finish will return ResponseTooLarge.
    #[must_use]
    pub fn feed(&mut self, chunk: &[u8]) -> bool {
        self.remaining = self.remaining.and_then(|n| n.checked_sub(chunk.len()));
        if self.remaining.is_none() {
            return false;
        }
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            if let Some(end) = part.strip_suffix(b"\n") {
                self.line.extend_from_slice(end);
                self.end_line();
            } else {
                self.line.extend_from_slice(part);
            }
        }
        true
    }

    fn end_line(&mut self) {
        let mut line = self.line.as_slice();
        while let Some(rest) = line.strip_suffix(b"\r") {
            line = rest;
        }
        if line.is_empty() {
            self.end_event();
        } else if let Some(value) = line.strip_prefix(b"data:") {
            self.data.extend_from_slice(value);
            self.data.push(b'\n');
        }
        self.line.clear();
    }

    fn end_event(&mut self) {
        if self.data.is_empty() {
            return;
        }
        let parsed = serde_json::from_slice::<Value>(&self.data);
        self.data.clear();
        // Non-JSON events (including [DONE]) do not terminate collection.
        let Ok(event) = parsed else {
            return;
        };
        match event["type"].as_str() {
            Some("response.failed" | "error") => {
                let error = if !event["response"].is_null() {
                    &event["response"]["error"]
                } else if !event["error"].is_null() {
                    &event["error"]
                } else {
                    &event
                };
                self.collector.error = Some(
                    error["message"]
                        .as_str()
                        .unwrap_or("search request failed")
                        .into(),
                );
            }
            Some("response.output_item.done") => {
                let item = &event["item"];
                if item["type"] == "web_search_call" {
                    self.collector.searched = true;
                    for source in items(&item["action"]["sources"])
                        .iter()
                        .filter_map(Item::new)
                    {
                        insert(&mut self.sources, source, self.count);
                    }
                } else if item["type"] == "message" {
                    for part in items(&item["content"]) {
                        self.collector
                            .answer
                            .push_str(part["text"].as_str().unwrap_or_default());
                        for note in items(&part["annotations"]) {
                            if note["type"] == "url_citation"
                                && let Some(hit) = Item::new(note)
                            {
                                insert(&mut self.collector.results, hit, self.count);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Flush an unterminated final event before ranking citations ahead of sources.
    pub fn finish(mut self) -> Value {
        if self.remaining.is_none() {
            return failure("ResponseTooLarge");
        }
        self.end_line();
        self.end_event();
        for source in self.sources {
            insert(&mut self.collector.results, source, self.count);
        }
        self.collector.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str) -> Request {
        prepare(Some(name), &json!({"query":"zig","count":2})).unwrap()
    }

    #[test]
    fn codex_and_openai_wire_and_citation_order() {
        for (name, path) in [("codex", "/codex/responses"), ("openai", "/responses")] {
            let req = request(name);
            assert_eq!(req.path, path);
            assert_eq!(
                req.body,
                json!({
                    "model":"gpt-6-luna","store":false,"stream":true,
                    "instructions":"Search the web and answer concisely, citing sources.",
                    "tools":[{"type":"web_search","search_context_size":"high"}],
                    "include":["web_search_call.action.sources"],"tool_choice":"required",
                    "input":[{"role":"user","content":[{"type":"input_text","text":"zig"}]}]
                })
            );
            let body = br#": comment
event: ignored
data: bad

data: {"type":"response.output_item.done",
data: "item":{"type":"web_search_call","action":{"sources":[{"url":"https://a.dev/1"},{"url":"https://a.dev/1"},{"url":"https://b.dev/2"},{"url":"c"}]}}}

data: {"type":"response.output_item.done","item":{"type":"message","content":[{"text":"answer "},{"text":"for zig","annotations":[{"type":"file_citation","url":"ignored"},{"type":"url_citation","url":"https://b.dev/2","title":"B page"},{"type":"url_citation","url":"https://b.dev/2"}]}]}}

data: [DONE]"#;
            assert_eq!(
                req.normalize(200, body),
                json!({"ok":true,"answer":"answer for zig","results":[
                    {"title":"B page","url":"https://b.dev/2","summary":""},
                    {"title":"https://a.dev/1","url":"https://a.dev/1","summary":""}
                ]})
            );
        }
    }

    #[test]
    fn responses_require_search_and_surface_errors() {
        let req = request("openai");
        let guess = br#"data: {"type":"response.output_item.done","item":{"type":"message","content":[{"text":"guess","annotations":[{"type":"url_citation","url":"b"}]}]}}"#;
        assert_eq!(
            req.normalize(200, guess),
            json!({"ok":false,"error":"model answered without searching"})
        );
        for event in [
            r#"{"type":"response.failed","response":{"error":{"message":"quota"}}}"#,
            r#"{"type":"error","error":{"message":"quota"}}"#,
            r#"{"type":"error","message":"quota"}"#,
        ] {
            let body = format!(
                "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"web_search_call\"}}}}\r\n\r\ndata:{event}"
            );
            assert_eq!(
                req.normalize(200, body.as_bytes()),
                json!({"ok":false,"error":"quota"})
            );
        }
    }

    fn check_splits(req: &Request, body: &[u8], expected: Value) {
        let whole = req.normalize(200, body);
        assert_eq!(whole, expected);
        for split in 0..=body.len() {
            let mut stream = req.responses_stream(200).unwrap();
            assert!(stream.feed(&body[..split]));
            assert!(stream.feed(&[]));
            assert!(stream.feed(&body[split..]));
            assert_eq!(stream.finish(), whole, "split at byte {split}");
        }
        let mut stream = req.responses_stream(200).unwrap();
        for byte in body.chunks(1) {
            assert!(stream.feed(byte));
        }
        assert_eq!(stream.finish(), whole);
    }

    #[test]
    fn responses_stream_citations_and_terminal_events() {
        let body = r#": keep-alive
data: malformed

data: {"type":"response.output_item.done",
data: "item":{"type":"web_search_call","action":{"sources":[{"url":"a"},{"url":"b"},{"url":"c"}]}}}

data: {"type":"response.output_item.done","item":{"type":"message","content":[{"text":"東京 🌐","annotations":[{"type":"url_citation","title":"Café","url":"c"}]}]}}

data: {"type":"response.completed"}"#
            .replace('\n', "\r\n");
        check_splits(
            &request("codex"),
            body.as_bytes(),
            json!({"ok":true,"answer":"東京 🌐","results":[
                {"url":"c","title":"Café","summary":""},
                {"url":"a","title":"a","summary":""}
            ]}),
        );
        for event in [
            r#"{"type":"response.failed","response":{"error":{"message":"limité"}}}"#,
            r#"{"type":"error","error":{"message":"limité"}}"#,
            r#"{"type":"error","message":"limité"}"#,
        ] {
            let failed = format!("{body}\r\n\r\ndata: [DONE]\r\n\r\ndata:{event}");
            check_splits(&request("openai"), failed.as_bytes(), failure("limité"));
        }
    }

    #[test]
    fn responses_stream_cumulative_limit_is_sticky() {
        let req = request("openai");
        let search = b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\"}}\n\n";
        let mut stream = req.responses_stream(200).unwrap();
        assert!(stream.feed(search));
        assert!(stream.collector.searched);
        assert!(stream.line.is_empty() && stream.data.is_empty());
        let padding = vec![b':'; MAX_RESPONSE_BYTES - search.len()];
        for part in padding.chunks(8192) {
            assert!(stream.feed(part));
        }
        assert!(stream.feed(&[]));
        assert!(!stream.feed(b"\n"));
        assert!(!stream.feed(&[]));
        assert_eq!(stream.finish(), failure("ResponseTooLarge"));

        let mut exact = req.responses_stream(200).unwrap();
        assert!(exact.feed(search));
        assert!(exact.feed(&padding));
        assert_eq!(exact.finish(), json!({"ok":true,"results":[]}));
    }

    #[test]
    fn responses_stream_only_for_successful_responses_routes() {
        assert!(request("codex").responses_stream(429).is_none());
        for name in ["anthropic", "deepseek"] {
            assert!(request(name).responses_stream(200).is_none());
        }
    }

    #[test]
    fn anthropic_wire_quotes_and_late_dates() {
        let req = request("anthropic");
        assert_eq!(req.path, "/v1/messages");
        assert_eq!(
            req.body,
            json!({
                "model":"claude-haiku-5-5","messages":[{"role":"user","content":"zig"}],
                "max_tokens":4096,"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":5}]
            })
        );
        let body = br#"{"content":[
          {"type":"web_search_tool_result","content":[
            {"url":"a","title":"A page","page_age":"May 1, 2026"},
            {"url":"c"},{"url":"b","title":"other","page_age":"today"}]},
          {"type":"text","text":"answer ","citations":[{"url":"b","title":"B page"}]},
          {"type":"text","text":"for zig","citations":[{"url":"b","cited_text":"quote"}]}
        ]}"#;
        assert_eq!(
            req.normalize(200, body),
            json!({"ok":true,"answer":"answer for zig","results":[
                {"title":"B page","url":"b","summary":"quote","date":"today"},
                {"title":"A page","url":"a","summary":"","date":"May 1, 2026"}
            ]})
        );
    }

    #[test]
    fn anthropic_and_deepseek_mock_results() {
        let a = "https://a.dev/1";
        let b = "https://b.dev/2";
        let message = json!({"content":[
            {"type":"server_tool_use","name":"web_search","input":{"query":"zig"}},
            {"type":"web_search_tool_result","content":[
                {"type":"web_search_result","url":a,"title":"A page","page_age":"May 1, 2026"}
            ]},
            {"type":"text","text":"answer for zig","citations":[
                {"type":"web_search_result_location","url":b,"title":"B page","cited_text":"quote"}
            ]}
        ]});
        assert_eq!(
            request("anthropic").normalize(200, message.to_string().as_bytes()),
            json!({"ok":true,"answer":"answer for zig","results":[
                {"title":"B page","url":b,"summary":"quote"},
                {"title":"A page","url":a,"date":"May 1, 2026","summary":""}
            ]})
        );
        let hits = json!({"results":[
            {"title":"A page","url":a,"snippet":"snip","summary":"sum","date":null},
            {"title":"B page","url":b,"snippet":"only snippet","summary":null,"date":"2026-01-02"}
        ]});
        assert_eq!(
            request("deepseek").normalize(200, hits.to_string().as_bytes()),
            json!({"ok":true,"results":[
                {"title":"A page","url":a,"summary":"sum"},
                {"title":"B page","url":b,"summary":"only snippet","date":"2026-01-02"}
            ]})
        );
    }

    #[test]
    fn anthropic_errors_and_empty_search() {
        let req = request("anthropic");
        for (body, error) in [
            (r#"{"type":"error","error":{"message":"busy"}}"#, "busy"),
            (
                r#"{"content":[{"type":"text","text":"guess","citations":[{"url":"b"}]}]}"#,
                "model answered without searching",
            ),
            (
                r#"{"content":[{"type":"web_search_tool_result","content":{"error_code":"max_uses_exceeded"}}]}"#,
                "web search failed: max_uses_exceeded",
            ),
        ] {
            assert_eq!(
                req.normalize(200, body.as_bytes()),
                json!({"ok":false,"error":error})
            );
        }
        assert_eq!(
            req.normalize(200, br#"{"content":[{"type":"server_tool_use"}]}"#),
            json!({"ok":true,"results":[]})
        );
    }

    #[test]
    fn deepseek_wire_snippets_and_cap() {
        let req = request("deepseek");
        assert_eq!(req.path, "/v1/tools/search");
        assert_eq!(req.body, json!({"query":"zig","count":2}));
        let body = br#"{"results":[{},{"url":"a","title":"A","summary":"sum","snippet":"skip","date":null},
            {"url":"a","summary":null,"snippet":"only snippet","date":"2026-01-02"},{"url":"c"}]}"#;
        assert_eq!(
            req.normalize(200, body),
            json!({"ok":true,"results":[
                {"title":"A","url":"a","summary":"sum"},
                {"title":"a","url":"a","summary":"only snippet","date":"2026-01-02"}
            ]})
        );
    }

    #[test]
    fn validation_precedes_provider_selection() {
        let invalid = "expected { query: string, count?: number }";
        let empty = "query must not be empty";
        let range = "count must be between 1 and 50";
        for (args, message) in [
            (json!({}), invalid),
            (json!({"query":1}), invalid),
            (json!({"query":""}), empty),
            (json!({"query":" \t\r\n"}), empty),
            (json!({"query":"x","count":0}), range),
            (json!({"query":"x","count":51}), range),
            (json!({"query":"x","count":null}), invalid),
            (json!({"query":"x","count":1.5}), invalid),
        ] {
            assert_eq!(
                prepare(None, &args).unwrap_err(),
                PrepareError::Arguments(message.into())
            );
        }
        for (name, msg) in [
            (None, "web search needs a configured provider"),
            (Some("xai"), "web search is not available for provider xai"),
        ] {
            assert_eq!(
                prepare(name, &json!({"query":"x"})).unwrap_err(),
                PrepareError::Unavailable(json!({"ok":false,"error":msg}))
            );
        }
        let deep = Some("deepseek");
        assert_eq!(
            prepare(deep, &json!({"query":" zig ","extra":true}))
                .unwrap()
                .body,
            json!({"query":" zig ","count":10})
        );
        assert!(prepare(deep, &json!({"query":"中".repeat(128),"count":50})).is_ok());
        assert_eq!(
            prepare(deep, &json!({"query":"中".repeat(129)})).unwrap_err(),
            PrepareError::Arguments(
                "query is 129 characters; DeepSeek search accepts at most 128".into()
            )
        );
    }

    #[test]
    fn response_bounds_and_malformed_json() {
        let req = request("deepseek");
        let prefix = "x".repeat(299);
        assert_eq!(
            req.normalize(429, format!("{prefix}中").as_bytes()),
            json!({"ok":false,"error":format!("HTTP 429: {prefix}")})
        );
        assert_eq!(
            req.normalize(200, &vec![0; MAX_RESPONSE_BYTES + 1]),
            json!({"ok":false,"error":"ResponseTooLarge"})
        );
        for name in ["deepseek", "anthropic"] {
            for (body, kind) in [("{", "UnexpectedEndOfInput"), ("not JSON", "SyntaxError")] {
                assert_eq!(
                    request(name).normalize(200, body.as_bytes()),
                    json!({"ok":false,"error":format!("invalid search response: {kind}")})
                );
            }
        }
    }
}
