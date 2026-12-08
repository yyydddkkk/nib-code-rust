use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use ureq::{Agent, http::Uri};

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

pub struct Reply {
    pub message: Message,
    pub finish_reason: String,
}

pub trait Provider {
    fn complete(&mut self, messages: &[Message]) -> Result<Reply>;
}

pub struct ChatCompletions {
    agent: Agent,
    endpoint: String,
    model: String,
    key: Option<String>,
}

impl ChatCompletions {
    pub fn new(base_url: &str, model: String, key: Option<String>) -> Result<Self> {
        let uri: Uri = base_url.parse().context("invalid provider base URL")?;
        let host = uri.host().context("provider URL requires a host")?;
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
        let agent = Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .new_agent();
        Ok(Self {
            agent,
            endpoint: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            model,
            key,
        })
    }
}

#[derive(Deserialize)]
struct Response {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
    finish_reason: String,
}

impl Provider for ChatCompletions {
    fn complete(&mut self, messages: &[Message]) -> Result<Reply> {
        let mut req = self.agent.post(&self.endpoint);
        if let Some(key) = &self.key {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        let mut response = req.send_json(json!({
            "model": self.model,
            "messages": messages,
            "stream": false,
            "tools": [{"type": "function", "function": {
                "name": "run",
                "description": "Evaluate JavaScript in a fresh isolated runtime. Only pure computation and console.log are available; no host files, shell, or network. Return the last expression or log results.",
                "parameters": {"type": "object", "properties": {"code": {"type": "string"}}, "required": ["code"], "additionalProperties": false}
            }}]
        })).map_err(|e| match e {
            ureq::Error::StatusCode(status) => anyhow::anyhow!("provider HTTP {status}"),
            _ => anyhow::anyhow!("provider request failed"),
        })?;
        ensure!(
            response.status().is_success(),
            "provider HTTP {}",
            response.status()
        );
        let mut result: Response = response
            .body_mut()
            .with_config()
            .limit(2 * 1024 * 1024)
            .read_json()
            .context("invalid provider response")?;
        if result.choices.len() != 1 {
            bail!("expected one provider choice");
        }
        let choice = result.choices.pop().unwrap();
        ensure!(
            matches!(choice.message, Message::Assistant { .. }),
            "expected assistant reply"
        );
        Ok(Reply {
            message: choice.message,
            finish_reason: choice.finish_reason,
        })
    }
}
