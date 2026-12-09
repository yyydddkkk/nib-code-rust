//! Bounded, incremental Chat Completions SSE and JSON decoding.
use super::{
    AttemptResult, ChatCompletions, Failure, FunctionCall, Message, Protocol, Reply, StreamEvent,
    ToolCall, Usage, protocols::Decoder, timing::Clock,
};
use http_body_util::BodyExt;
use hyper::body::Incoming;
type HttpResponse = http::Response<Incoming>;
use serde::Deserialize;

pub(super) const MAX_EVENT: usize = 2 * 1024 * 1024;
pub(super) const MAX_STREAM: usize = 16 * 1024 * 1024;
const MAX_CALLS: usize = 65;

#[derive(Default)]
struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
    pending: bool,
}

impl Sse {
    fn feed(&mut self, byte: u8) -> AttemptResult<Option<Vec<u8>>> {
        if byte != b'\n' {
            if self.line.len() >= MAX_EVENT {
                return Err(Failure::terminal("provider SSE line exceeds limit"));
            }
            self.line.push(byte);
            return Ok(None);
        }
        let end = self
            .line
            .iter()
            .rposition(|&b| b != b'\r')
            .map_or(0, |i| i + 1);
        let line = &self.line[..end];
        let result = if line.is_empty() && self.pending {
            self.pending = false;
            Some(std::mem::take(&mut self.data))
        } else {
            let colon = line.iter().position(|&b| b == b':').unwrap_or(line.len());
            if &line[..colon] == b"data" {
                let value = &line[(colon + 1).min(line.len())..];
                let value = value.strip_prefix(b" ").unwrap_or(value);
                if self.data.len() + value.len() + usize::from(self.pending) > MAX_EVENT {
                    return Err(Failure::terminal("provider SSE event exceeds limit"));
                }
                if self.pending {
                    self.data.push(b'\n');
                }
                self.pending = true;
                self.data.extend_from_slice(value);
            }
            None
        };
        self.line.clear();
        Ok(result)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_cache_hit_tokens: u64,
    prompt_tokens_details: Option<TokenDetails>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TokenDetails {
    cached_tokens: u64,
    cache_write_tokens: u64,
}

impl From<WireUsage> for Usage {
    fn from(u: WireUsage) -> Self {
        let (hit, write) = u
            .prompt_tokens_details
            .map_or((u.prompt_cache_hit_tokens, 0), |d| {
                (d.cached_tokens, d.cache_write_tokens)
            });
        Self {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            prompt_cache_hit_tokens: hit,
            prompt_cache_write_tokens: write,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Chunk {
    choices: Option<Vec<Choice>>,
    usage: Option<WireUsage>,
    error: Option<serde::de::IgnoredAny>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Choice {
    index: usize,
    finish_reason: Option<String>,
    delta: Delta,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    tool_calls: Vec<CallDelta>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CallDelta {
    index: usize,
    id: Option<String>,
    function: FunctionDelta,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct Accumulator {
    text: String,
    reasoning: String,
    calls: Vec<PartialCall>,
    usage: Usage,
    finish_reason: Option<String>,
}

fn invalid() -> Failure {
    Failure::retry("InvalidResponse: invalid provider response").named("InvalidResponse")
}

impl Accumulator {
    fn push(
        &mut self,
        data: &[u8],
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<()> {
        let chunk: Chunk = serde_json::from_slice(data).map_err(|_| invalid())?;
        if chunk.error.is_some() {
            return Err(
                Failure::terminal("provider stream reported an error").named("ProviderFailed")
            );
        }
        let choices = chunk.choices.ok_or_else(invalid)?;
        if choices.len() > 1 || choices.iter().any(|c| c.index != 0) {
            return Err(invalid());
        }
        if let Some(usage) = chunk.usage {
            self.usage = usage.into();
        }
        for choice in choices {
            if let Some(reason) = choice.finish_reason {
                self.finish_reason = Some(reason);
            }
            let d = choice.delta;
            if let Some(reasoning) = d.reasoning_content.filter(|v| !v.is_empty()) {
                clock.content(reasoning.len())?;
                self.reasoning.push_str(&reasoning);
                emit(StreamEvent::Reasoning(reasoning));
                clock.check()?;
            }
            if let Some(text) = d.content.filter(|v| !v.is_empty()) {
                clock.content(text.len())?;
                self.text.push_str(&text);
                emit(StreamEvent::Text(text));
                clock.check()?;
            }
            for call in d.tool_calls {
                if call.index >= MAX_CALLS {
                    return Err(
                        Failure::terminal("too many provider tool calls").named("TooManyToolCalls")
                    );
                }
                if self.calls.len() <= call.index {
                    self.calls.resize_with(call.index + 1, PartialCall::default);
                }
                let partial = &mut self.calls[call.index];
                if let Some(id) = call.id {
                    partial.id.push_str(&id);
                }
                if let Some(name) = call.function.name {
                    partial.name.push_str(&name);
                }
                if let Some(args) = call.function.arguments {
                    clock.content(args.len())?;
                    partial.arguments.push_str(&args);
                    if !args.is_empty() {
                        clock.arguments(call.index, args.len())?;
                        emit(StreamEvent::ToolArguments {
                            index: call.index,
                            bytes: args.len(),
                        });
                        clock.check()?;
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> AttemptResult<Reply> {
        let finish_reason = self.finish_reason.unwrap_or_else(|| {
            if self.calls.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            }
        });
        let calls = self
            .calls
            .into_iter()
            .map(|p| ToolCall {
                id: p.id,
                kind: "function".into(),
                function: FunctionCall {
                    name: p.name,
                    arguments: p.arguments,
                },
            })
            .collect::<Vec<_>>();
        validate_calls(&calls, &finish_reason)?;
        Ok(Reply {
            message: Message::Assistant {
                content: Some(self.text),
                phase: None,
                tool_calls: calls,
                step_effort: None,
                legacy_reasoning: None,
                reasoning_content: (!self.reasoning.is_empty()).then_some(self.reasoning),
                continuation: None,
            },
            finish_reason,
            usage: self.usage,
        })
    }
}

fn validate_calls(calls: &[ToolCall], finish_reason: &str) -> AttemptResult<()> {
    if calls.len() > MAX_CALLS {
        return Err(Failure::terminal("too many provider tool calls").named("TooManyToolCalls"));
    }
    let mut ids = std::collections::BTreeSet::new();
    if (finish_reason == "tool_calls" && calls.is_empty())
        || calls.iter().any(|c| {
            c.id.is_empty()
                || c.function.name.is_empty()
                || c.kind != "function"
                || !ids.insert(&c.id)
        })
    {
        return Err(invalid());
    }
    Ok(())
}

// Hyper yields decoded data frames and optional trailers. Only data frames
// count toward model attempt bytes; trailers and framing are not progress.
pub(super) async fn chunk(
    response: &mut HttpResponse,
) -> Result<Option<bytes::Bytes>, hyper::Error> {
    while let Some(frame) = response.body_mut().frame().await {
        if let Ok(data) = frame?.into_data() {
            return Ok(Some(data));
        }
    }
    Ok(None)
}

async fn read(
    response: &mut HttpResponse,
    clock: &Clock<'_>,
) -> AttemptResult<Option<bytes::Bytes>> {
    let chunk = clock
        .wait(chunk(response))
        .await?
        .map_err(|_| Failure::retry("provider response read failed"))?;
    clock.bytes(chunk.as_ref().map_or(0, |b| b.len()))?;
    Ok(chunk)
}

pub(super) async fn stream(
    response: &mut HttpResponse,
    clock: &Clock<'_>,
    emit: &mut dyn FnMut(StreamEvent),
    provider: Option<&ChatCompletions>,
) -> AttemptResult<Reply> {
    let mut parser = Sse::default();
    let mut reply = Accumulator::default();
    let mut other = provider
        .filter(|p| p.wire.protocol != Protocol::ChatCompletions)
        .map(|p| Decoder::new(p.wire.protocol));
    let mut total = 0;
    loop {
        let Some(chunk) = read(response, clock).await? else {
            return Err(Failure::retry(if provider.is_some_and(|p| p.wire.provider == "codex") {
                "Codex stream failed: IncompleteResponse: the stream ended before a complete response; the Step was not committed."
            } else if other.is_some() {
                "IncompleteResponse: missing provider completion event"
            } else {
                "incomplete provider response: missing [DONE]"
            })
            .named("IncompleteResponse"));
        };
        emit(StreamEvent::Data(chunk.len()));
        total += chunk.len();
        if total > MAX_STREAM {
            return Err(Failure::terminal("provider stream exceeds limit"));
        }
        for &byte in &chunk {
            if let Some(data) = parser.feed(byte)? {
                clock.check()?;
                if let Some(decoder) = other.as_mut() {
                    if let Some(reply) = decoder.push(&data, provider.unwrap(), clock, emit)? {
                        return Ok(reply);
                    }
                    continue;
                }
                if data == b"[DONE]" {
                    return reply.finish();
                }
                reply.push(&data, clock, emit)?;
            }
        }
    }
}

#[derive(Deserialize)]
struct Response {
    choices: Vec<FullChoice>,
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct FullChoice {
    message: Message,
    finish_reason: String,
}

pub(super) async fn nonstream(
    response: &mut HttpResponse,
    clock: &Clock<'_>,
    emit: &mut dyn FnMut(StreamEvent),
) -> AttemptResult<Reply> {
    let mut data = Vec::new();
    loop {
        let Some(chunk) = read(response, clock).await? else {
            break;
        };
        emit(StreamEvent::Data(chunk.len()));
        if data.len() + chunk.len() > MAX_EVENT {
            return Err(Failure::terminal("provider JSON response exceeds limit"));
        }
        data.extend_from_slice(&chunk);
    }
    let mut response: Response = serde_json::from_slice(&data).map_err(|_| invalid())?;
    if response.choices.len() != 1 {
        return Err(invalid());
    }
    let choice = response.choices.pop().unwrap();
    let Message::Assistant {
        content,
        reasoning_content,
        tool_calls,
        ..
    } = &choice.message
    else {
        return Err(invalid());
    };
    validate_calls(tool_calls, &choice.finish_reason)?;
    if let Some(reasoning) = reasoning_content.as_ref().filter(|v| !v.is_empty()) {
        clock.content(reasoning.len())?;
        emit(StreamEvent::Reasoning(reasoning.clone()));
        clock.check()?;
    }
    if let Some(text) = content.as_ref().filter(|v| !v.is_empty()) {
        clock.content(text.len())?;
        emit(StreamEvent::Text(text.clone()));
        clock.check()?;
    }
    for (index, call) in tool_calls.iter().enumerate() {
        let bytes = call.function.arguments.len();
        clock.content(bytes)?;
        if bytes > 0 {
            emit(StreamEvent::ToolArguments { index, bytes });
            clock.check()?;
        }
    }
    Ok(Reply {
        message: choice.message,
        finish_reason: choice.finish_reason,
        usage: response.usage.map(Into::into).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_joins_data_lines_and_ignores_comments() {
        let mut s = Sse::default();
        let mut events = Vec::new();
        for b in
            b": keep-alive\r\nevent: msg\ndata: {\"a\":1}\r\ndata:2\r\r\n\r\r\n\ndata: [DONE]\n\n"
        {
            if let Some(data) = s.feed(*b).unwrap() {
                events.push(data);
            }
        }
        assert_eq!(events, [b"{\"a\":1}\n2".to_vec(), b"[DONE]".to_vec()]);
    }

    #[test]
    fn chat_rejects_multiple_choices_and_duplicate_call_ids() {
        use std::sync::atomic::AtomicBool;
        use std::time::Instant;
        let cancel = AtomicBool::new(false);
        let clock = Clock::new(super::super::Limits::default(), &cancel, Instant::now());
        for data in [
            br#"{"choices":[{"index":1,"delta":{"content":"wrong"}}]}"#.as_slice(),
            br#"{"choices":[{"delta":{"content":"one"}},{"delta":{"content":"two"}}]}"#.as_slice(),
        ] {
            let mut accumulator = Accumulator::default();
            assert!(
                accumulator
                    .push(data, &clock, &mut |_| panic!("unexpected delta"))
                    .is_err()
            );
        }
        let mut accumulator = Accumulator::default();
        accumulator.push(br#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"same","function":{"name":"run","arguments":"{}"}},{"index":1,"id":"same","function":{"name":"run","arguments":"{}"}}]}}]}"#, &clock, &mut |_| {}).unwrap();
        assert!(accumulator.finish().is_err());
    }

    #[test]
    fn sse_bounds_line_and_event() {
        let mut s = Sse {
            line: vec![b'x'; MAX_EVENT],
            ..Default::default()
        };
        assert!(s.feed(b'x').is_err());
        let mut s = Sse {
            data: vec![b'x'; MAX_EVENT],
            pending: true,
            ..Default::default()
        };
        for b in b"data: x" {
            s.feed(*b).unwrap();
        }
        assert!(s.feed(b'\n').is_err());
    }
}
