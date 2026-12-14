mod decode;
mod metrics;
#[cfg(test)]
mod protocol_tests;
mod protocols;
mod query;
mod search;
mod side;
#[cfg(test)]
mod tests;
mod timing;
mod transport;
mod websocket;
mod wire;

use anyhow::{Result, bail, ensure};
use http::Uri;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<nib::image::Image>,
        #[serde(flatten)]
        local: LocalUser,
    },
    Assistant {
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continuation: Option<Box<Continuation>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_effort: Option<StepEffort>,
        // A Zig legacy custom token has no protocol until its service is resolved.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        legacy_reasoning: Option<Value>,
    },
    Tool {
        tool_call_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<nib::image::Image>,
    },
}

impl Message {
    /// Summaries and forked sessions carry labels, never parent image storage.
    pub(crate) fn omit_images(&mut self) {
        if let Self::User {
            content, images, ..
        }
        | Self::Tool {
            content, images, ..
        } = self
        {
            for image in images.drain(..) {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&image.omitted_text());
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalUser {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_kind: Option<nib::background::Kind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interjection: bool,
}
impl LocalUser {
    pub fn ordinary(&self) -> bool {
        self.source
            .as_deref()
            .is_none_or(|source| !matches!(source, "background" | "undo"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepEffort {
    pub effort: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Continuation {
    pub provider: String,
    pub model: String,
    pub protocol: Protocol,
    // Complete, ordered output, not display text.
    #[serde(default)]
    pub items: Vec<Value>,
    // Legacy logs can contain only reasoning, rather than the entire output.
    #[serde(default = "complete_output")]
    pub includes_output: bool,
    pub effort: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
}

impl Continuation {
    pub(crate) fn compatible(&self, provider: &str, model: &str, protocol: Protocol) -> bool {
        self.provider == provider
            && self.protocol == protocol
            && (protocol == Protocol::ChatCompletions
                || (!self.model.is_empty() && self.model == model))
    }
}

fn complete_output() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    ChatCompletions,
    Responses,
    AnthropicMessages,
}

/// Resolved wire configuration; no filesystem or environment discovery.
#[derive(Clone)]
pub struct WireConfig {
    pub provider: String,
    pub protocol: Protocol,
    pub custom_run: bool,
    pub vision: bool,
    pub account_id: Option<String>,
    pub cache_key: String,
    pub reasoning_summary: bool,
    pub fast: bool,
    pub codex_websocket: bool,
    pub max_output: Option<u32>,
    pub key_hint: String,
    pub allow_keyless: bool,
}

impl Default for WireConfig {
    fn default() -> Self {
        Self {
            provider: "chat_completions".into(),
            protocol: Protocol::ChatCompletions,
            custom_run: false,
            vision: false,
            account_id: None,
            cache_key: String::new(),
            reasoning_summary: false,
            fast: false,
            codex_websocket: true,
            max_output: None,
            key_hint: "NIB_API_KEY".into(),
            allow_keyless: false,
        }
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub prompt_cache_hit_tokens: u64,
    pub prompt_cache_write_tokens: u64,
}

pub struct Reply {
    pub message: Message,
    pub finish_reason: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttemptReport {
    pub start_ms: u64,
    pub end_ms: u64,
    pub bytes: u64,
    pub content_bytes: u64,
    pub first_data_ms: Option<u64>,
    pub first_content_ms: Option<u64>,
    pub last_content_ms: Option<u64>,
    pub max_gap_ms: Option<u64>,
    pub max_content_gap_ms: Option<u64>,
    pub error: Option<String>,
    pub error_name: Option<&'static str>,
    pub transport: &'static str,
    pub metadata: Box<TransportMetadata>,
    pub codes: Vec<metrics::ArgumentTiming>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TransportMetadata {
    pub incremental: bool,
    pub full_reason: Option<&'static str>,
    pub input_items: Option<usize>,
    pub input_bytes: Option<usize>,
    pub mismatch_index: Option<usize>,
    pub fallback: Option<TransportFallback>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransportFallback {
    pub reason: String,
    pub at: u64,
    pub detail: Option<String>,
}

impl TransportFallback {
    fn new(reason: impl Into<String>, detail: Option<String>) -> Self {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self {
            reason: reason.into(),
            at,
            detail,
        }
    }
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    AttemptStarted,
    Data(usize),
    AttemptFinished(AttemptReport),
    Text(String),
    Reasoning(String),
    ToolArguments {
        index: usize,
        bytes: usize,
    },
    Retry {
        attempt: usize,
        delay_ms: u64,
        reason: String,
    },
}

pub(crate) struct QueryParent {
    pub session_id: String,
    pub journal: crate::session::log::Journal,
    pub directory: std::path::PathBuf,
    pub cwd: std::path::PathBuf,
    pub snapshot: Vec<Message>,
    pub agent_sessions: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
}
pub trait Provider {
    // Session owns the stable cache identity, including inherited fork routes.
    fn set_cache_key(&mut self, _key: &str) {}

    fn begin_turn(&mut self) {}
    fn clear_previous_response(&mut self) {}
    fn context_identity(&self) -> Option<(&str, &str, Protocol)> {
        None
    }
    fn advertised_tool_tokens(&self) -> u64 {
        0
    }
    fn keeps_partial_reasoning(&self) -> bool {
        false
    }
    fn partial_continuation(&self) -> Option<Box<Continuation>> {
        None
    }

    fn search_capability(
        &self,
    ) -> Option<std::sync::Arc<dyn nib::tools::search::web::SearchCapability>> {
        None
    }
    fn supports_images(&self) -> bool {
        false
    }
    fn isolated_query(
        &self,
        _limits: nib::background::QueryLimits,
        _small_model: Option<&str>,
        _parent: Option<QueryParent>,
    ) -> Option<std::sync::Arc<dyn nib::background::QueryCapability>> {
        None
    }

    fn complete(
        &mut self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<Reply>;

    /// Context summarization: implementations should disable tools and bound output.
    fn summarize(
        &mut self,
        messages: &[Message],
        _max_tokens: u64,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<Reply> {
        self.complete(messages, on_event, cancel)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub idle: Duration,
    pub content: Duration,
    pub request: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(300),
            content: Duration::from_secs(120),
            request: Duration::from_secs(300),
        }
    }
}

pub struct ChatCompletions {
    endpoint: String,
    wire: WireConfig,
    model: String,
    key: Option<String>,
    effort: String,
    thinking: Option<bool>,
    deepseek: bool,
    limits: Limits,
    transport: transport::Transport,
    websocket_degraded: std::cell::RefCell<Option<TransportFallback>>,
    ws_reset_reason: std::cell::Cell<&'static str>,
    codex_login: Option<CodexLogin>,
}

struct CodexLogin {
    issuer: nib::auth::oauth::Issuer,
    nib_home: std::path::PathBuf,
    codex_home: std::path::PathBuf,
    tokens: std::cell::RefCell<nib::auth::Tokens>,
}

/// A summary has a caller-planned output budget and no externally visible deltas.
#[derive(Clone, Copy)]
enum RequestMode {
    Interactive,
    Query,
    ChildQuery,
    Summary { max_tokens: u32 },
}

impl RequestMode {
    fn tools_allowed(self) -> bool {
        matches!(self, Self::Interactive)
    }
    fn summary_tokens(self) -> Option<u32> {
        match self {
            Self::Interactive | Self::Query | Self::ChildQuery => None,
            Self::Summary { max_tokens } => Some(max_tokens),
        }
    }
}

impl ChatCompletions {
    #[cfg(test)]
    pub fn new(base_url: &str, model: String, key: Option<String>) -> Result<Self> {
        Self::resolved(base_url, model, key, WireConfig::default())
    }

    fn endpoint_path(wire: &WireConfig) -> &'static str {
        match wire.protocol {
            Protocol::ChatCompletions => "/chat/completions",
            Protocol::Responses if wire.provider == "codex" => "/codex/responses",
            Protocol::Responses => "/responses",
            Protocol::AnthropicMessages => "/v1/messages",
        }
    }

    pub fn resolved(
        base_url: &str,
        model: String,
        key: Option<String>,
        wire: WireConfig,
    ) -> Result<Self> {
        let uri: Uri = base_url
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid provider base URL"))?;
        let host = uri
            .host()
            .ok_or_else(|| anyhow::anyhow!("provider URL requires a host"))?;
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        ensure!(
            uri.scheme_str() == Some("https") || (loopback && uri.scheme_str() == Some("http")),
            "provider requires HTTPS (except loopback HTTP)"
        );
        ensure!(
            uri.query().is_none() && !base_url.contains(['#', '@']),
            "provider URL must not include query, fragment or credentials"
        );
        ensure!(!model.trim().is_empty(), "model must not be empty");
        ensure!(
            loopback || wire.allow_keyless || key.as_ref().is_some_and(|k| !k.is_empty()),
            "set NIB_API_KEY for the selected endpoint"
        );
        ensure!(
            !wire.provider.is_empty(),
            "provider identity must not be empty"
        );
        ensure!(
            wire.provider != "codex" || wire.protocol == Protocol::Responses,
            "Codex requires Responses protocol"
        );
        let path = Self::endpoint_path(&wire);
        Ok(Self {
            endpoint: format!("{}{path}", base_url.trim_end_matches('/')),
            wire,
            model,
            key,
            effort: "default".into(),
            thinking: None,
            deepseek: true,
            limits: Limits::default(),
            transport: transport::Transport::new(loopback)?,
            websocket_degraded: std::cell::RefCell::new(None),
            ws_reset_reason: std::cell::Cell::new("first_request"),
            codex_login: None,
        })
    }

    pub fn set_effort(&mut self, effort: &str) -> Result<()> {
        ensure!(
            matches!(
                effort,
                "default"
                    | "off"
                    | "none"
                    | "minimal"
                    | "low"
                    | "medium"
                    | "high"
                    | "xhigh"
                    | "max"
            ),
            "invalid reasoning effort"
        );
        self.effort = effort.into();
        self.thinking = match effort {
            "default" => None,
            "off" => Some(false),
            _ => Some(true),
        };
        Ok(())
    }

    /// Effective configuration keeps explicit thinking separate from effort.
    pub fn configure_reasoning(
        &mut self,
        thinking: Option<bool>,
        effort: Option<&str>,
        deepseek: bool,
    ) -> Result<()> {
        self.set_effort(effort.unwrap_or("default"))?;
        self.thinking = thinking;
        self.deepseek = deepseek;
        Ok(())
    }

    pub fn logged_effort(&self) -> &str {
        wire::logged_effort(self)
    }

    pub fn configure_codex_login(
        &mut self,
        issuer: &str,
        nib_home: std::path::PathBuf,
        codex_home: std::path::PathBuf,
        tokens: nib::auth::Tokens,
    ) -> Result<()> {
        self.codex_login = Some(CodexLogin {
            issuer: nib::auth::oauth::Issuer::new(issuer)?,
            nib_home,
            codex_home,
            tokens: std::cell::RefCell::new(tokens),
        });
        Ok(())
    }

    fn request_credentials(&self) -> (Option<String>, Option<String>) {
        if let Some(login) = &self.codex_login {
            let tokens = login.tokens.borrow();
            (
                Some(tokens.access_token.clone()),
                Some(tokens.account_id.clone()),
            )
        } else {
            (self.key.clone(), self.wire.account_id.clone())
        }
    }

    async fn current_codex_login(
        &self,
        rejected: Option<&str>,
        clock: &timing::Clock<'_>,
    ) -> AttemptResult<()> {
        let Some(login) = &self.codex_login else {
            return Ok(());
        };
        let fresh = clock
            .wait(login.issuer.current_login(
                &login.nib_home,
                &login.codex_home,
                rejected,
                time::OffsetDateTime::now_utc().unix_timestamp(),
            ))
            .await?
            .map_err(|error| Failure::terminal(error.to_string()).named("InvalidCredentials"))?;
        let mut current = login.tokens.borrow_mut();
        if current.access_token != fresh.access_token || current.account_id != fresh.account_id {
            self.transport.reset_session_socket();
        }
        *current = fresh;
        Ok(())
    }

    pub fn set_limits(&mut self, limits: Limits) -> Result<()> {
        let now = Instant::now();
        ensure!(
            [limits.idle, limits.content, limits.request]
                .into_iter()
                .all(|d| !d.is_zero() && now.checked_add(d).is_some()),
            "provider limits must be positive, representable durations"
        );
        self.limits = limits;
        Ok(())
    }

    fn body(&self, messages: &[Message]) -> Result<Value> {
        self.body_for(messages, RequestMode::Interactive)
    }

    fn body_for(&self, messages: &[Message], mode: RequestMode) -> Result<Value> {
        let summary_tokens = mode.summary_tokens();
        let tool = json!({
            "name": "run",
            "description": "Evaluate JavaScript in a fresh runtime with explicitly scoped workspace file tools, top-level await, and console.log. No shell or network access. Return the last expression or log results.",
            "parameters": {"type": "object", "properties": {"code": {"type": "string"}, "cwd": {"type":"string"}}, "required": ["code"], "additionalProperties": false}
        });
        let rerun = json!({
            "name":"rerun",
            "description":"Execute a previously completed Run in this Session from the beginning, with optional ordered exact source edits. Prior effects may repeat. Each old_text must match exactly once.",
            "parameters":{"type":"object","properties":{"base":{"type":"string"},"edits":{"type":"array","items":{"type":"object","properties":{"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["old_text","new_text"],"additionalProperties":false}}},"required":["base"],"additionalProperties":false}
        });
        if self.wire.protocol != Protocol::ChatCompletions {
            return wire::body(self, messages, &tool, &rerun, mode);
        }
        let tools = mode.tools_allowed().then(
            || json!([{"type":"function","function":tool},{"type":"function","function":rerun}]),
        );
        let thinking = if summary_tokens.is_some() {
            Some(false)
        } else {
            self.thinking
        };
        Ok(self.chat_body(
            messages,
            tools,
            summary_tokens.or(self.wire.max_output),
            thinking,
        ))
    }

    fn chat_body(
        &self,
        messages: &[Message],
        tools: Option<Value>,
        max_tokens: Option<u32>,
        thinking: Option<bool>,
    ) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if let Some(tools) = tools {
            body["tools"] = tools;
        }
        // Strip opaque continuation from Chat wire messages, and only replay
        // reasoning from the matching Chat service (or legacy untagged Chat).
        let mut budget = wire::ImageBudget::new(messages, self.wire.vision);
        let mut pending_images = Vec::new();
        let mut follow_ups = Vec::new();
        let wire_messages = body["messages"].as_array_mut().unwrap();
        for (i, (wire_message, message)) in wire_messages.iter_mut().zip(messages).enumerate() {
            if let Message::Tool { images, .. } = message {
                wire_message.as_object_mut().unwrap().remove("images");
                let last = !matches!(messages.get(i + 1), Some(Message::Tool { .. }));
                if let Some(follow) =
                    budget.follow_up(&mut pending_images, images, nib::image::Wire::Chat, last)
                {
                    follow_ups.push((i + 1, follow));
                }
            }
            if let Message::User {
                content, images, ..
            } = message
            {
                for key in [
                    "images",
                    "source",
                    "background_id",
                    "background_kind",
                    "background_ok",
                    "interjection",
                ] {
                    wire_message.as_object_mut().unwrap().remove(key);
                }
                if !images.is_empty() {
                    wire_message["content"] =
                        json!(budget.parts(content, images, nib::image::Wire::Chat));
                }
            }
            if let Message::Assistant { continuation, .. } = message {
                let object = wire_message.as_object_mut().unwrap();
                object.remove("continuation");
                object.remove("phase");
                object.remove("step_effort");
                object.remove("legacy_reasoning");
                if object.get("content").is_some_and(Value::is_null) {
                    object.remove("content");
                }
                if continuation.as_ref().is_some_and(|c| !self.matches(c)) {
                    object.remove("reasoning_content");
                }
            }
        }
        for (index, follow) in follow_ups.into_iter().rev() {
            wire_messages.insert(index, follow);
        }
        if let Some(max) = max_tokens {
            body["max_tokens"] = json!(max);
        }
        if self.deepseek
            && let Some(on) = thinking
        {
            body["thinking"] = json!({"type": if on { "enabled" } else { "disabled" }});
        }
        if thinking == Some(false) {
            if !self.deepseek {
                body["reasoning_effort"] = json!("none");
            }
        } else if self.effort != "default" {
            body["reasoning_effort"] = json!(self.effort);
        }
        body
    }

    fn fast_requested(&self) -> bool {
        self.wire.provider == "codex"
            && self.wire.fast
            && matches!(
                self.model.as_str(),
                "gpt-6.2-sol"
                    | "gpt-6.2-astra"
                    | "gpt-6.1-sol"
                    | "gpt-6.1-terra"
                    | "gpt-6-astra"
                    | "gpt-6-sol"
                    | "gpt-6-luna"
                    | "gpt-5.6-luna"
                    | "gpt-5.6-sol"
                    | "gpt-5.6-terra"
                    | "gpt-5.5"
            )
    }

    fn matches(&self, continuation: &Continuation) -> bool {
        continuation.compatible(&self.wire.provider, &self.model, self.wire.protocol)
    }

    fn continuation(&self, items: Vec<Value>) -> Box<Continuation> {
        Box::new(Continuation {
            provider: self.wire.provider.clone(),
            model: self.model.clone(),
            protocol: self.wire.protocol,
            items,
            includes_output: true,
            effort: self.effort.clone(),
            response_id: None,
        })
    }

    #[cfg(test)]
    fn attempt(
        &self,
        body: &Value,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> AttemptResult<Reply> {
        self.attempt_at(body, on_event, cancel, Instant::now())
    }

    fn attempt_at(
        &self,
        body: &Value,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
        step_started: Instant,
    ) -> AttemptResult<Reply> {
        check_cancel(cancel)?;
        let clock = timing::Clock::new(self.limits, cancel, step_started)
            .with_websocket(self.websocket_requested());
        if self.wire.provider == "codex" && !self.websocket_requested() {
            if let Some(fallback) = self.websocket_degraded.borrow().as_ref() {
                clock.set_fallback(fallback.clone());
                clock.set_full_reason("sse_fallback");
            } else {
                clock.set_full_reason("sse_configured");
            }
        }
        on_event(StreamEvent::AttemptStarted);
        let result = self.transport.run(async {
            clock.check()?;
            let bytes = serde_json::to_vec(body)
                .map_err(|_| Failure::terminal("invalid provider request"))?;
            let result = self
                .transport
                .request_provider(self, bytes, &clock, on_event)
                .await;
            clock.check_result(result)
        });
        let result = result.map_err(|mut failure| {
            if failure.reason == AUTH_FAILURE {
                failure.reason = format!("{AUTH_FAILURE}; check {}", self.wire.key_hint);
            }
            failure
        });
        if result.is_err() && self.websocket_requested() {
            self.ws_reset_reason.set("reconnect");
        }
        clock.finish(result, on_event)
    }

    fn websocket_requested(&self) -> bool {
        self.wire.provider == "codex"
            && self.wire.codex_websocket
            && self.websocket_degraded.borrow().is_none()
    }
}

const AUTH_FAILURE: &str = "provider HTTP 401";
const MAX_ATTEMPTS: usize = 5;
const POLL: Duration = Duration::from_millis(20);
type AttemptResult<T> = std::result::Result<T, Failure>;

#[derive(Debug)]
struct Failure {
    reason: String,
    error_name: &'static str,
    retry: bool,
    fallback: bool,
    immediate: bool,
    delay_ms: Option<u64>,
}

impl Failure {
    fn is_transient(&self) -> bool {
        self.retry
            && !matches!(
                self.error_name,
                "HttpStatus"
                    | "InvalidCredentials"
                    | "ProviderFailed"
                    | "Canceled"
                    | "OutOfMemory"
                    | "TooManyToolCalls"
            )
    }

    fn retry(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            error_name: "ProviderFailure",
            retry: true,
            fallback: false,
            immediate: false,
            delay_ms: None,
        }
    }

    fn fallback(reason: impl Into<String>) -> Self {
        Self {
            fallback: true,
            ..Self::retry(reason)
        }
    }

    fn immediate(reason: impl Into<String>) -> Self {
        Self {
            immediate: true,
            ..Self::retry(reason)
        }
    }

    fn named(mut self, error_name: &'static str) -> Self {
        self.error_name = error_name;
        self
    }

    fn terminal(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            error_name: "ProviderFailure",
            retry: false,
            fallback: false,
            immediate: false,
            delay_ms: None,
        }
    }
}

fn check_cancel(cancel: &AtomicBool) -> AttemptResult<()> {
    if cancel.load(Ordering::Acquire) {
        Err(Failure::terminal("provider request canceled").named("Canceled"))
    } else {
        Ok(())
    }
}

fn wait_retry(delay: Duration, cancel: &AtomicBool) -> AttemptResult<()> {
    let start = Instant::now();
    loop {
        check_cancel(cancel)?;
        let remaining = delay.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(POLL.min(remaining));
    }
}

impl Provider for ChatCompletions {
    fn set_cache_key(&mut self, key: &str) {
        if self.wire.cache_key != key {
            self.transport.reset_session_socket();
            self.websocket_degraded.borrow_mut().take();
            self.ws_reset_reason.set("first_request");
            self.wire.cache_key = key.to_owned();
        }
    }

    fn begin_turn(&mut self) {
        self.transport.clear_turn_state();
    }

    fn clear_previous_response(&mut self) {
        self.transport.clear_previous_response();
        self.ws_reset_reason.set("compaction");
    }

    fn context_identity(&self) -> Option<(&str, &str, Protocol)> {
        Some((&self.wire.provider, &self.model, self.wire.protocol))
    }

    fn advertised_tool_tokens(&self) -> u64 {
        self.body(&[])
            .ok()
            .and_then(|body| {
                body.get("tools")
                    .map(|tools| tools.to_string().len() as u64 / 3)
            })
            .unwrap_or(0)
    }

    fn keeps_partial_reasoning(&self) -> bool {
        self.wire.protocol == Protocol::ChatCompletions && self.thinking != Some(false)
    }
    fn partial_continuation(&self) -> Option<Box<Continuation>> {
        self.keeps_partial_reasoning()
            .then(|| self.continuation(vec![]))
    }

    fn search_capability(
        &self,
    ) -> Option<std::sync::Arc<dyn nib::tools::search::web::SearchCapability>> {
        Some(search::capability(self))
    }
    fn supports_images(&self) -> bool {
        self.wire.vision
    }
    fn isolated_query(
        &self,
        limits: nib::background::QueryLimits,
        small_model: Option<&str>,
        parent: Option<QueryParent>,
    ) -> Option<std::sync::Arc<dyn nib::background::QueryCapability>> {
        Some(std::sync::Arc::new(query::IsolatedQuery::new(
            self,
            limits,
            small_model,
            parent,
        )))
    }

    fn complete(
        &mut self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<Reply> {
        self.complete_body(
            self.body(messages)?,
            RequestMode::Interactive,
            on_event,
            cancel,
        )
    }

    fn summarize(
        &mut self,
        messages: &[Message],
        max_tokens: u64,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<Reply> {
        // CompactPlan reserves at most 2048 tokens for the handoff. Protocols
        // that cannot honor that exact cap encode their own minimum or length hint.
        ensure!(
            (1..=2048).contains(&max_tokens),
            "invalid compaction summary budget"
        );
        let mode = RequestMode::Summary {
            max_tokens: max_tokens as u32,
        };
        self.complete_body(self.body_for(messages, mode)?, mode, on_event, cancel)
    }
}

impl ChatCompletions {
    fn complete_body(
        &mut self,
        body: Value,
        mode: RequestMode,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<Reply> {
        self.complete_with(body, mode, on_event, cancel, Self::attempt_at)
    }

    fn complete_with(
        &mut self,
        body: Value,
        mode: RequestMode,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
        mut request: impl FnMut(
            &Self,
            &Value,
            &mut dyn FnMut(StreamEvent),
            &AtomicBool,
            Instant,
        ) -> AttemptResult<Reply>,
    ) -> Result<Reply> {
        check_cancel(cancel).map_err(|e| anyhow::anyhow!(e.reason))?;
        let step_started = Instant::now();
        let mut immediate_used = false;
        for attempt in 1..=MAX_ATTEMPTS {
            let mut visible = false;
            let result = request(
                self,
                &body,
                &mut |event| {
                    visible |= matches!(event, StreamEvent::Text(_) | StreamEvent::Reasoning(_));
                    on_event(event);
                },
                cancel,
                step_started,
            );
            match result {
                Err(failure) if cancel.load(Ordering::Acquire) || !failure.is_transient() => {
                    bail!(failure.reason)
                }
                Err(failure) if failure.immediate && !immediate_used && attempt < MAX_ATTEMPTS => {
                    immediate_used = true;
                }
                Ok(mut reply) => {
                    if let Message::Assistant { continuation, .. } = &mut reply.message
                        && continuation.is_none()
                    {
                        *continuation = Some(self.continuation(vec![]));
                    }
                    return Ok(reply);
                }
                Err(failure)
                    if (visible
                        && matches!(mode, RequestMode::Interactive)
                        && self.wire.provider != "codex")
                        || attempt == MAX_ATTEMPTS =>
                {
                    bail!(failure.reason)
                }
                Err(failure) => {
                    let delay_ms = failure.delay_ms.unwrap_or(1000 << (attempt - 1));
                    on_event(StreamEvent::Retry {
                        attempt,
                        delay_ms,
                        reason: failure.reason,
                    });
                    wait_retry(Duration::from_millis(delay_ms), cancel)
                        .map_err(|e| anyhow::anyhow!(e.reason))?;
                }
            }
        }
        unreachable!()
    }
}
