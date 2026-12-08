mod decode;
mod metrics;
#[cfg(test)]
mod tests;
mod timing;
mod transport;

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
    },
    Assistant {
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Default, Debug, Clone, Serialize)]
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
    pub codes: Vec<metrics::ArgumentTiming>,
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

pub trait Provider {
    fn complete(
        &mut self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<Reply>;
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
    model: String,
    key: Option<String>,
    key_hint: String,
    effort: String,
    thinking: Option<bool>,
    deepseek: bool,
    limits: Limits,
    transport: transport::Transport,
}

impl ChatCompletions {
    pub fn new(base_url: &str, model: String, key: Option<String>) -> Result<Self> {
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
            loopback || key.as_ref().is_some_and(|k| !k.is_empty()),
            "set NIB_API_KEY for the selected endpoint"
        );
        Ok(Self {
            endpoint: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            model,
            key,
            key_hint: "NIB_API_KEY".into(),
            effort: "default".into(),
            thinking: None,
            deepseek: true,
            limits: Limits::default(),
            transport: transport::Transport::new(loopback)?,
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

    pub fn set_key_hint(&mut self, hint: &str) {
        self.key_hint = hint.into();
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

    fn body(&self, messages: &[Message]) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
            "tools": [{"type": "function", "function": {
                "name": "run",
                "description": "Evaluate JavaScript in a fresh isolated runtime. Only pure computation and console.log are available; no host files, shell, or network. Return the last expression or log results.",
                "parameters": {"type": "object", "properties": {"code": {"type": "string"}}, "required": ["code"], "additionalProperties": false}
            }}]
        });
        if self.deepseek
            && let Some(on) = self.thinking
        {
            body["thinking"] = json!({"type": if on { "enabled" } else { "disabled" }});
        }
        if self.thinking == Some(false) {
            if !self.deepseek {
                body["reasoning_effort"] = json!("none");
            }
        } else if self.effort != "default" {
            body["reasoning_effort"] = json!(self.effort);
        }
        body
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
        let clock = timing::Clock::new(self.limits, cancel, step_started);
        on_event(StreamEvent::AttemptStarted);
        let result = self.transport.run(async {
            clock.check()?;
            let bytes = serde_json::to_vec(body)
                .map_err(|_| Failure::terminal("invalid provider request"))?;
            let result = self
                .transport
                .request(&self.endpoint, self.key.as_deref(), bytes, &clock, on_event)
                .await;
            clock.check()?;
            result
        });
        let result = result.map_err(|mut failure| {
            if failure.reason == AUTH_FAILURE {
                failure.reason = format!("{AUTH_FAILURE}; check {}", self.key_hint);
            }
            failure
        });
        clock.finish(result, on_event)
    }
}

const AUTH_FAILURE: &str = "provider HTTP 401";
const MAX_ATTEMPTS: usize = 5;
const POLL: Duration = Duration::from_millis(20);
type AttemptResult<T> = std::result::Result<T, Failure>;

#[derive(Debug)]
struct Failure {
    reason: String,
    retry: bool,
}

impl Failure {
    fn retry(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry: true,
        }
    }

    fn terminal(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry: false,
        }
    }
}

fn check_cancel(cancel: &AtomicBool) -> AttemptResult<()> {
    if cancel.load(Ordering::Acquire) {
        Err(Failure::terminal("provider request canceled"))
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
    fn complete(
        &mut self,
        messages: &[Message],
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<Reply> {
        check_cancel(cancel).map_err(|e| anyhow::anyhow!(e.reason))?;
        let body = self.body(messages);
        let step_started = Instant::now();
        for attempt in 1..=MAX_ATTEMPTS {
            let mut visible = false;
            let result = self.attempt_at(
                &body,
                &mut |event| {
                    visible |= matches!(event, StreamEvent::Text(_) | StreamEvent::Reasoning(_));
                    on_event(event);
                },
                cancel,
                step_started,
            );
            match result {
                Ok(reply) => return Ok(reply),
                Err(failure) if !failure.retry || visible || attempt == MAX_ATTEMPTS => {
                    bail!(failure.reason)
                }
                Err(failure) => {
                    let delay_ms = 1000 << (attempt - 1);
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
