//! Responses and Messages stream state machines. Only explicit completion
//! can produce an assistant message; deltas never become executable calls.
use super::{
    AttemptResult, ChatCompletions, Failure, FunctionCall, Message, Protocol, Reply, StreamEvent,
    ToolCall, Usage, timing::Clock,
};
use serde_json::{Value, json};

use super::decode::{MAX_EVENT, MAX_STREAM};
use std::collections::{BTreeMap, BTreeSet};

fn invalid() -> Failure {
    Failure::retry("InvalidResponse: invalid provider response").named("InvalidResponse")
}
fn incomplete() -> Failure {
    Failure::retry(
        "IncompleteResponse: the stream ended before a complete response; the Step was not committed",
    ).named("IncompleteResponse")
}
fn string<'a>(v: &'a Value, key: &str) -> AttemptResult<&'a str> {
    v[key].as_str().ok_or_else(invalid)
}
fn index(v: &Value, key: &str) -> AttemptResult<usize> {
    let index = match v.get(key) {
        None => 0, // Legacy providers omit the first slot.
        Some(value) => value.as_u64().ok_or_else(invalid)?,
    };
    if index > 256 {
        return Err(invalid());
    }
    Ok(index as usize)
}
fn optional_string<'a>(v: &'a Value, key: &str) -> AttemptResult<Option<&'a str>> {
    match &v[key] {
        Value::Null => Ok(None),
        value => value.as_str().map(Some).ok_or_else(invalid),
    }
}
fn optional_object(v: &Value) -> AttemptResult<()> {
    if !v.is_null() && !v.is_object() {
        return Err(invalid());
    }
    Ok(())
}
fn tokens(v: &Value, key: &str) -> AttemptResult<u64> {
    match &v[key] {
        Value::Null => Ok(0),
        value => value.as_u64().ok_or_else(invalid),
    }
}
fn text_delta(
    text: &str,
    reasoning: bool,
    clock: &Clock<'_>,
    emit: &mut dyn FnMut(StreamEvent),
) -> AttemptResult<()> {
    if !text.is_empty() {
        clock.content(text.len())?;
        emit(if reasoning {
            StreamEvent::Reasoning(text.into())
        } else {
            StreamEvent::Text(text.into())
        });
        clock.check()?;
    }
    Ok(())
}
fn arguments(
    index: usize,
    text: &str,
    clock: &Clock<'_>,
    emit: &mut dyn FnMut(StreamEvent),
) -> AttemptResult<()> {
    if !text.is_empty() {
        clock.content(text.len())?;
        clock.arguments(index, text.len())?;
        emit(StreamEvent::ToolArguments {
            index,
            bytes: text.len(),
        });
        clock.check()?;
    }
    Ok(())
}

pub(super) enum Decoder {
    Responses(Responses),
    Anthropic(Anthropic),
}

impl Decoder {
    pub(super) fn new(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Responses => Self::Responses(Responses::default()),
            Protocol::AnthropicMessages => Self::Anthropic(Anthropic::default()),
            _ => unreachable!(),
        }
    }

    pub(super) fn push(
        &mut self,
        data: &[u8],
        p: &ChatCompletions,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<Option<Reply>> {
        if data.len() > MAX_EVENT {
            return Err(Failure::terminal("provider event exceeds limit"));
        }
        let total = match self {
            Self::Responses(r) => &mut r.bytes,
            Self::Anthropic(a) => &mut a.bytes,
        };
        *total = total.saturating_add(data.len());
        if *total > MAX_STREAM {
            return Err(Failure::terminal("provider stream exceeds limit"));
        }
        let v: Value = serde_json::from_slice(data).map_err(|_| match self {
            Self::Responses(r) if p.wire.provider == "codex" => r.decode_failure(),
            _ => invalid(),
        })?;
        match self {
            Self::Responses(r) => {
                if p.wire.provider != "codex" {
                    return r.push(v, p, clock, emit);
                }
                let event = v["type"]
                    .as_str()
                    .filter(|s| {
                        s.len() <= 80
                            && s.starts_with("response.")
                            && s.bytes()
                                .all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_')
                    })
                    .unwrap_or("other_event");
                let event = safe_detail(event, p);
                let index = v["output_index"].as_u64().unwrap_or(0);
                let result = r.push(v, p, clock, emit).map_err(|failure| {
                    match failure.error_name {
                        "InvalidResponse" if index>256 => Failure::retry(format!("InvalidResponse: Codex event={event}, output_index={index}")).named("InvalidResponse"),
                        "InvalidResponse" => r.decode_failure(),
                        "IncompleteResponse" => Failure::retry("Codex stream failed: IncompleteResponse: the stream ended before a complete response; the Step was not committed.").named("IncompleteResponse"),
                        _ => failure,
                    }
                });
                if result.is_ok() {
                    r.last_event = Some((event, index));
                }
                result
            }
            Self::Anthropic(a) => a.push(v, p, clock, emit),
        }
    }
}

#[derive(Default)]
pub(super) struct Responses {
    bytes: usize,
    pending: BTreeSet<usize>,
    argument_slots: BTreeSet<usize>,
    items: BTreeMap<usize, Value>,
    text: String,
    reasoning: String,
    last_event: Option<(String, u64)>,
}

impl Responses {
    fn decode_failure(&self) -> Failure {
        let (event, index) = self
            .last_event
            .as_ref()
            .map(|(event, index)| (event.as_str(), *index))
            .unwrap_or(("before_event", 0));
        Failure::retry(format!(
            "Codex event decode failed: InvalidResponse; last event={event}, output_index={index}"
        ))
        .named("InvalidResponse")
    }

    fn push(
        &mut self,
        v: Value,
        p: &ChatCompletions,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<Option<Reply>> {
        index(&v, "output_index")?;
        match string(&v, "type")? {
            "response.output_text.delta" | "response.refusal.delta" => {
                let delta = string(&v, "delta")?;
                text_delta(delta, false, clock, emit)?;
                self.text.push_str(delta);
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = string(&v, "delta")?;
                text_delta(delta, true, clock, emit)?;
                self.reasoning.push_str(delta);
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let i = index(&v, "output_index")?;
                if self.items.contains_key(&i) {
                    return Err(invalid());
                }
                self.argument_slots.insert(i);
                arguments(i, string(&v, "delta")?, clock, emit)?;
            }
            "response.output_item.added" => {
                let i = index(&v, "output_index")?;
                if self.items.contains_key(&i) || !self.pending.insert(i) {
                    return Err(invalid());
                }
                let item = &v["item"];
                let field = match item["type"].as_str() {
                    Some("function_call") => "arguments",
                    Some("custom_tool_call") => "input",
                    _ => "",
                };
                if let Some(args) = item
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|args| !args.is_empty())
                {
                    clock.arguments(i, args.len())?;
                }
            }
            "response.output_item.done" => {
                let i = index(&v, "output_index")?;
                if !v["item"].is_object() || self.items.insert(i, v["item"].clone()).is_some() {
                    return Err(invalid());
                }
                self.pending.remove(&i);
            }
            "response.failed" | "response.incomplete" | "error" => {
                return Err(response_error(&v, p));
            }
            "response.completed" | "response.done" => {
                let response = &v["response"];
                if !response.is_object() {
                    return Err(invalid());
                }
                if optional_string(response, "status")?.is_some_and(|s| s != "completed") {
                    return Err(response_error(&v, p));
                }
                if !self.pending.is_empty() {
                    return Err(incomplete());
                }
                let response_id = optional_string(response, "id")?
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                if !response["output"].is_null()
                    && !response["output"]
                        .as_array()
                        .is_some_and(|items| items.len() <= 257)
                {
                    return Err(invalid());
                }
                if self.items.is_empty()
                    && let Some(items) = response["output"].as_array()
                {
                    self.items.extend(items.iter().cloned().enumerate());
                }
                if self.argument_slots.iter().any(|i| {
                    !self.items.get(i).is_some_and(|item| {
                        matches!(
                            item["type"].as_str(),
                            Some("function_call" | "custom_tool_call")
                        )
                    })
                }) {
                    return Err(incomplete());
                }
                let mut calls = Vec::new();
                let mut final_text = String::new();
                let mut phase = None;
                let mut items = Vec::new();
                let mut replayable = true;
                for (i, item) in std::mem::take(&mut self.items) {
                    if i != items.len() {
                        return Err(invalid());
                    }
                    if optional_string(&item, "status")?.is_some_and(|s| s != "completed") {
                        return Err(incomplete());
                    }
                    match string(&item, "type")? {
                        "message" => {
                            if let Some(value) = optional_string(&item, "phase")? {
                                phase = Some(value.to_owned());
                            }
                            let content = item["content"].as_array().ok_or_else(invalid)?;
                            for part in content {
                                match string(part, "type")? {
                                    "output_text" => final_text.push_str(string(part, "text")?),
                                    "refusal" => final_text.push_str(string(part, "refusal")?),
                                    _ => replayable = false,
                                }
                            }
                            replayable &= optional_string(&item, "role")? == Some("assistant");
                        }
                        "reasoning" => {}
                        "function_call" | "custom_tool_call" => {
                            let custom = item["type"] == "custom_tool_call";
                            let wire = string(&item, if custom { "input" } else { "arguments" })?;
                            let args = if custom {
                                json!({"code":wire}).to_string()
                            } else {
                                wire.into()
                            };
                            push_call(&mut calls, &item, "call_id", custom, args)?;
                            clock.bind_arguments(i, calls.len() - 1, wire.len())?;
                        }
                        // New output types may not be replayable as input. Keep the
                        // supported portable text/calls and opaque reasoning instead.
                        _ => replayable = false,
                    }
                    items.push(item);
                }
                replayable &= self.text == final_text || self.text.is_empty();
                if !replayable {
                    items.retain(|item| item["type"] == "reasoning");
                }
                let u = &response["usage"];
                optional_object(u)?;
                optional_object(&u["input_tokens_details"])?;
                let usage = Usage {
                    prompt_tokens: tokens(u, "input_tokens")?,
                    completion_tokens: tokens(u, "output_tokens")?,
                    prompt_cache_hit_tokens: tokens(&u["input_tokens_details"], "cached_tokens")?,
                    prompt_cache_write_tokens: tokens(
                        &u["input_tokens_details"],
                        "cache_write_tokens",
                    )?,
                };
                if self.text.is_empty() && !final_text.is_empty() {
                    text_delta(&final_text, false, clock, emit)?;
                    self.text = final_text;
                }
                let mut completed = reply(
                    p,
                    std::mem::take(&mut self.text),
                    std::mem::take(&mut self.reasoning),
                    calls,
                    items,
                    usage,
                );
                if let Message::Assistant {
                    continuation: Some(c),
                    phase: output_phase,
                    ..
                } = &mut completed.message
                {
                    c.response_id = response_id;
                    c.includes_output = replayable;
                    *output_phase = phase;
                }
                return Ok(Some(completed));
            }
            _ => {}
        }
        Ok(None)
    }
}

fn response_error(v: &Value, p: &ChatCompletions) -> Failure {
    let error = v["response"]["error"]
        .as_object()
        .or_else(|| v["error"].as_object());
    let e = error
        .map(|e| Value::Object(e.clone()))
        .unwrap_or_else(|| v.clone());
    let numeric = e["code"].as_u64().map(|n| n.to_string());
    let code = v["response"]["incomplete_details"]["reason"]
        .as_str()
        .or_else(|| e["code"].as_str())
        .or(numeric.as_deref())
        .or_else(|| {
            error
                .and_then(|object| object.get("type"))
                .and_then(Value::as_str)
        })
        .unwrap_or("unknown");
    let status = e["status_code"]
        .as_u64()
        .or_else(|| e["status"].as_u64())
        .or_else(|| v["status_code"].as_u64())
        .or_else(|| v["status"].as_u64())
        .or_else(|| {
            code.trim_start_matches("http_")
                .trim_start_matches("HTTP ")
                .parse()
                .ok()
        })
        .unwrap_or(0);
    let fatal = (400..500).contains(&status) && status != 429
        || matches!(
            code,
            "context_length_exceeded"
                | "insufficient_quota"
                | "usage_not_included"
                | "invalid_prompt"
                | "invalid_request_error"
                | "invalid_request"
                | "bad_request"
                | "unauthorized"
                | "authentication_error"
                | "invalid_api_key"
                | "permission_denied"
                | "forbidden"
                | "not_found"
                | "method_not_allowed"
                | "request_too_large"
                | "unsupported_media_type"
                | "unprocessable_entity"
                | "cyber_policy"
                | "previous_response_not_found"
        );
    let limited = !fatal && (status == 429 || code == "rate_limit_exceeded");
    let delay_ms = if limited && p.wire.provider == "codex" {
        e["message"].as_str().and_then(retry_delay_ms)
    } else {
        None
    };
    // Error messages are untrusted. Omit auth bodies and redact selected credentials.
    let mut detail = if matches!(status, 401 | 403)
        || matches!(
            code,
            "unauthorized"
                | "authentication_error"
                | "invalid_api_key"
                | "permission_denied"
                | "forbidden"
        ) {
        "check credentials".into()
    } else {
        safe_detail(
            e["message"]
                .as_str()
                .or_else(|| v["response"]["incomplete_details"]["reason"].as_str())
                .unwrap_or("No error message was provided"),
            p,
        )
    };
    if let Some(ms) = delay_ms
        && retry_delay_ms(&detail).is_none()
    {
        detail.truncate(detail.floor_char_boundary(260));
        detail.push_str(&format!("… try again in {ms}ms"));
    }
    Failure {
        error_name: if fatal {
            "ProviderFailed"
        } else if limited {
            "RateLimited"
        } else if code == "websocket_connection_limit_reached" {
            "WebSocketConnectionLimit"
        } else {
            "ProviderTransient"
        },
        retry: !fatal,
        fallback: false,
        immediate: false,
        delay_ms,
        reason: format!(
            "{} stream failed: {}: {}; the Step was not committed.",
            if p.wire.provider == "codex" {
                "Codex"
            } else {
                &p.wire.provider
            },
            safe_detail(code, p),
            detail
        ),
    }
}

pub(super) fn retry_delay_ms(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    for (i, needle) in lower.match_indices("try again in ") {
        let rest = lower[i + needle.len()..].trim_start();
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let Ok(number) = rest[..end].parse::<f64>() else {
            continue;
        };
        let unit = rest[end..].trim_start();
        let ms = if unit.starts_with("ms") {
            number
        } else if unit.starts_with('s') {
            number * 1000.0
        } else {
            continue;
        };
        if ms.is_finite() && ms >= 0.0 && ms < u64::MAX as f64 {
            return Some(ms.ceil() as u64);
        }
    }
    None
}

pub(super) fn redact_credentials(s: &str, p: &ChatCompletions) -> String {
    let mut text = s.to_owned();
    let active = p.codex_login.as_ref().map(|login| login.tokens.borrow());
    for secret in [
        p.key.as_deref(),
        p.wire.account_id.as_deref(),
        active.as_ref().map(|tokens| tokens.access_token.as_str()),
        active.as_ref().map(|tokens| tokens.account_id.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    {
        if text.contains(secret) {
            text = text.replace(secret, "[redacted]");
        }
    }
    text
}

fn safe_detail(s: &str, p: &ChatCompletions) -> String {
    let text = redact_credentials(s, p);
    let mut clipped = String::new();
    for c in text.chars().filter(|c| !c.is_control()) {
        if clipped.len() + c.len_utf8() > 300 {
            break;
        }
        clipped.push(c);
    }
    clipped
}

fn push_call(
    calls: &mut Vec<ToolCall>,
    item: &Value,
    id_key: &str,
    custom: bool,
    args: String,
) -> AttemptResult<()> {
    let id = string(item, id_key)?;
    let name = string(item, "name")?;
    if calls.len() >= 64 {
        return Err(Failure::terminal("too many provider tool calls").named("TooManyToolCalls"));
    }
    if id.is_empty() || name.is_empty() || calls.iter().any(|c| c.id == id) {
        return Err(invalid());
    }
    calls.push(ToolCall {
        id: id.into(),
        kind: if custom { "custom" } else { "function" }.into(),
        function: FunctionCall {
            name: name.into(),
            arguments: args,
        },
    });
    Ok(())
}

fn reply(
    p: &ChatCompletions,
    text: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    items: Vec<Value>,
    usage: Usage,
) -> Reply {
    Reply {
        finish_reason: if calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        }
        .into(),
        usage,
        message: Message::Assistant {
            content: Some(text),
            phase: None,
            tool_calls: calls,
            step_effort: None,
            legacy_reasoning: None,
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            continuation: Some(p.continuation(items)),
        },
    }
}

struct Block {
    value: Value,
    args: String,
    done: bool,
}

#[derive(Default)]
pub(super) struct Anthropic {
    bytes: usize,
    blocks: Vec<Block>,
    started: bool,
    reason: Option<String>,
    usage: Value,
}

impl Anthropic {
    fn merge_usage(&mut self, usage: &Value) -> AttemptResult<()> {
        optional_object(usage)?;
        for key in [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ] {
            if !usage[key].is_null() {
                self.usage[key] = json!(tokens(usage, key)?);
            }
        }
        Ok(())
    }

    fn push(
        &mut self,
        v: Value,
        p: &ChatCompletions,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<Option<Reply>> {
        index(&v, "index")?;
        match string(&v, "type")? {
            "error" => {
                let kind = v["error"]["type"].as_str().unwrap_or("api_error");
                let transient =
                    matches!(kind, "overloaded_error" | "api_error" | "rate_limit_error");
                return Err(Failure {
                    error_name: if kind == "rate_limit_error" {
                        "RateLimited"
                    } else if transient {
                        "ProviderTransient"
                    } else {
                        "ProviderFailed"
                    },
                    retry: transient,
                    fallback: false,
                    immediate: false,
                    delay_ms: None,
                    reason: format!(
                        "{}: {}; the Step was not committed",
                        p.wire.provider,
                        safe_detail(kind, p)
                    ),
                });
            }
            "message_start" => {
                if self.started
                    || !self.blocks.is_empty()
                    || self.reason.is_some()
                    || !v["message"].is_object()
                {
                    return Err(invalid());
                }
                self.started = true;
                self.merge_usage(&v["message"]["usage"])?;
            }
            "content_block_start" => {
                if !self.started
                    || self.reason.is_some()
                    || index(&v, "index")? != self.blocks.len()
                    || !v["content_block"].is_object()
                {
                    return Err(invalid());
                }
                let mut block = v["content_block"].clone();
                for key in ["text", "thinking", "signature"] {
                    if block.get(key).is_some() {
                        string(&block, key)?;
                    }
                }
                match string(&block, "type")? {
                    "text" if block.get("text").is_none() => block["text"] = json!(""),
                    "thinking" if block.get("thinking").is_none() => block["thinking"] = json!(""),
                    _ => {}
                }
                self.blocks.push(Block {
                    value: block,
                    args: String::new(),
                    done: false,
                });
            }
            "content_block_delta" => {
                let i = index(&v, "index")?;
                let b = self
                    .blocks
                    .get_mut(i)
                    .filter(|b| !b.done)
                    .ok_or_else(invalid)?;
                let d = &v["delta"];
                let kind = string(d, "type")?;
                match kind {
                    "text_delta" | "thinking_delta" | "signature_delta" => {
                        let (block_kind, key) = match kind {
                            "text_delta" => ("text", "text"),
                            "thinking_delta" => ("thinking", "thinking"),
                            _ => ("thinking", "signature"),
                        };
                        if b.value["type"] != block_kind {
                            return Err(invalid());
                        }
                        let text = string(d, key)?;
                        let value = &mut b.value[key];
                        if value.is_null() {
                            *value = json!("");
                        }
                        let Value::String(accumulated) = value else {
                            return Err(invalid());
                        };
                        accumulated.push_str(text);
                        if key != "signature" {
                            text_delta(text, key == "thinking", clock, emit)?;
                        }
                    }
                    "input_json_delta" => {
                        if b.value["type"] != "tool_use" {
                            return Err(invalid());
                        }
                        let args = string(d, "partial_json")?;
                        b.args.push_str(args);
                        arguments(i, args, clock, emit)?;
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let b = self
                    .blocks
                    .get_mut(index(&v, "index")?)
                    .filter(|b| !b.done)
                    .ok_or_else(invalid)?;
                b.done = true;
            }
            "message_delta" => {
                if !self.started {
                    return Err(incomplete());
                }
                self.merge_usage(&v["usage"])?;
                optional_object(&v["delta"])?;
                if let Some(reason) = optional_string(&v["delta"], "stop_reason")? {
                    if self.reason.as_deref().is_some_and(|old| old != reason) {
                        return Err(invalid());
                    }
                    self.reason = Some(reason.into());
                }
            }
            "message_stop" => {
                if !self.started {
                    return Err(incomplete());
                }
                let reason = self.reason.as_deref().ok_or_else(incomplete)?;
                if !matches!(reason, "end_turn" | "tool_use" | "stop_sequence") {
                    return Err(Failure::terminal(format!(
                        "{} incomplete output: {}",
                        p.wire.provider,
                        safe_detail(reason, p)
                    ))
                    .named("ProviderFailed"));
                }
                if self.blocks.iter().any(|b| !b.done) {
                    return Err(incomplete());
                }
                let mut text = String::new();
                let mut reasoning = String::new();
                let mut calls = Vec::new();
                let mut items = Vec::new();
                for (i, mut b) in std::mem::take(&mut self.blocks).into_iter().enumerate() {
                    match string(&b.value, "type")? {
                        "text" => text.push_str(string(&b.value, "text")?),
                        "thinking" => {
                            if string(&b.value, "signature")?.is_empty() {
                                return Err(invalid());
                            }
                            reasoning.push_str(string(&b.value, "thinking")?);
                        }
                        "redacted_thinking" => {
                            string(&b.value, "data")?;
                        }
                        "tool_use" => {
                            if !b.args.is_empty() {
                                b.value["input"] =
                                    serde_json::from_str(&b.args).map_err(|_| invalid())?;
                            }
                            if !b.value["input"].is_object() {
                                return Err(invalid());
                            }
                            let args = b.value["input"].to_string();
                            let wire_len = if b.args.is_empty() {
                                args.len()
                            } else {
                                b.args.len()
                            };
                            push_call(&mut calls, &b.value, "id", false, args)?;
                            clock.bind_arguments(i, calls.len() - 1, wire_len)?;
                        }
                        _ => return Err(invalid()),
                    }
                    items.push(b.value);
                }
                if (reason == "tool_use") != !calls.is_empty() {
                    return Err(invalid());
                }
                let u = &self.usage;
                let hit = tokens(u, "cache_read_input_tokens")?;
                let write = tokens(u, "cache_creation_input_tokens")?;
                let usage = Usage {
                    prompt_tokens: tokens(u, "input_tokens")?
                        .saturating_add(hit)
                        .saturating_add(write),
                    completion_tokens: tokens(u, "output_tokens")?,
                    prompt_cache_hit_tokens: hit,
                    prompt_cache_write_tokens: write,
                };
                return Ok(Some(reply(p, text, reasoning, calls, items, usage)));
            }
            _ => {}
        }
        Ok(None)
    }
}
