//! Protocol-specific serialization of portable history.
use super::{ChatCompletions, Message, Protocol, RequestMode};
use anyhow::{Result, ensure};
use nib::image::{Image, MAX_PER_RUN, Part, Wire};
use serde_json::{Value, json};

// Bound total pixel payload per request, prioritizing the newest references.
// Older references remain visible as text, without opening their files.
pub(super) struct ImageBudget {
    skip: usize,
    vision: bool,
}
impl ImageBudget {
    pub(super) fn new(messages: &[Message], vision: bool) -> Self {
        let count = messages
            .iter()
            .fold(0usize, |count, message| match message {
                Message::User { images, .. } | Message::Tool { images, .. } => {
                    count.saturating_add(images.len())
                }
                _ => count,
            });
        Self {
            skip: count.saturating_sub(MAX_PER_RUN),
            vision,
        }
    }
    pub(super) fn parts(&mut self, text: &str, images: &[Image], wire: Wire) -> Vec<Value> {
        let mut parts = vec![Part::Text(text.into()).wire(wire)];
        parts.extend(images.iter().map(|image| self.image(image, wire)));
        parts
    }

    fn image(&mut self, image: &Image, wire: Wire) -> Value {
        let include = self.skip == 0;
        self.skip = self.skip.saturating_sub(1);
        image.part(self.vision && include).wire(wire)
    }

    // Hosts without multipart tool results need one synthetic user message
    // after the whole tool group. Never insert it into Session history.
    pub(super) fn follow_up(
        &mut self,
        pending: &mut Vec<Value>,
        images: &[Image],
        wire: Wire,
        last: bool,
    ) -> Option<Value> {
        for image in images {
            pending.push(Part::Text(format!("[tool result image: {}]", image.name)).wire(wire));
            pending.push(self.image(image, wire));
        }
        if !last || pending.is_empty() {
            return None;
        }
        let mut message = json!({"role":"user"});
        message["content"] = Value::Array(std::mem::take(pending));
        Some(message)
    }
}

pub(super) fn body(
    p: &ChatCompletions,
    messages: &[Message],
    tool: &Value,
    rerun: &Value,
    mode: RequestMode,
) -> Result<Value> {
    match p.wire.protocol {
        Protocol::Responses => responses(p, messages, tool, rerun, mode),
        Protocol::AnthropicMessages => anthropic(p, messages, tool, rerun, mode),
        Protocol::ChatCompletions => unreachable!(),
    }
}

fn developer_system(p: &ChatCompletions) -> bool {
    if !matches!(p.wire.provider.as_str(), "codex" | "openai") {
        return false;
    }
    let name = p
        .model
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let Some(version) = name.strip_prefix("gpt-") else {
        return false;
    };
    let mut parts = version.split(['-', '.']);
    let major = parts
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    major > 6 || major == 6 && minor >= 2
}

fn responses(
    p: &ChatCompletions,
    messages: &[Message],
    tool: &Value,
    rerun: &Value,
    mode: RequestMode,
) -> Result<Value> {
    let summary_tokens = mode.summary_tokens();
    let mut input = Vec::new();
    let mut pending_images = Vec::new();
    let mut budget = ImageBudget::new(messages, p.wire.vision);
    let developer = developer_system(p);
    let mut instructions = "You are a helpful assistant.";
    for (i, message) in messages.iter().enumerate() {
        match message {
            Message::System { content } => {
                if developer {
                    if !content.is_empty() {
                        input.push(json!({"role":"developer","content":content}));
                    }
                } else {
                    instructions = content;
                }
            }
            Message::User {
                content, images, ..
            } => {
                // Responses (including Codex) uses a length instruction rather
                // than max_output_tokens, which is not accepted by all services.
                let content = match summary_tokens {
                    Some(n) if i + 1 == messages.len() => {
                        format!("{content}\nKeep the summary within {n} tokens.")
                    }
                    _ => content.clone(),
                };
                let content = if images.is_empty() {
                    json!(content)
                } else {
                    json!(budget.parts(&content, images, Wire::Responses))
                };
                input.push(json!({"role":if matches!(mode,RequestMode::Query)&&p.wire.provider=="codex"&&i==1 {"developer"}else{"user"},"content":content}));
            }
            Message::Assistant {
                content,
                tool_calls,
                continuation,
                phase,
                ..
            } => {
                if let Some(c) = continuation
                    .as_ref()
                    .filter(|c| p.matches(c) && !c.items.is_empty())
                {
                    // Normalized ordered output keeps phases and encrypted reasoning.
                    for item in &c.items {
                        input.push(if c.includes_output {
                            normalize(item)?
                        } else {
                            item.clone()
                        });
                    }
                    if c.includes_output {
                        continue;
                    }
                }
                if let Some(text) = content.as_ref().filter(|t| !t.is_empty()) {
                    let mut item = json!({"role":"assistant","content":text});
                    let phase = phase.as_deref().or_else(|| {
                        continuation.as_ref().and_then(|c| {
                            c.items
                                .iter()
                                .rev()
                                .filter(|item| item["type"] == "message")
                                .find_map(|item| item["phase"].as_str())
                        })
                    });
                    if let Some(phase) = phase {
                        item["phase"] = json!(phase);
                    }
                    input.push(item);
                }
                for call in tool_calls {
                    if call.kind == "custom" {
                        let args: Value = serde_json::from_str(&call.function.arguments)?;
                        let code = args["code"]
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("missing custom tool input"))?;
                        input.push(json!({"type":"custom_tool_call","call_id":call.id,"name":call.function.name,"input":code}));
                    } else {
                        input.push(json!({"type":"function_call","call_id":call.id,"name":call.function.name,"arguments":call.function.arguments}));
                    }
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                images,
            } => {
                let custom = messages[..i].iter().any(|m| matches!(m, Message::Assistant { tool_calls, .. } if tool_calls.iter().any(|c| c.id == *tool_call_id && c.kind == "custom")));
                let mut item = json!({"type":if custom {"custom_tool_call_output"} else {"function_call_output"}, "call_id":tool_call_id});
                let inline = matches!(p.wire.provider.as_str(), "codex" | "openai");
                item["output"] = if inline && !images.is_empty() {
                    Value::Array(budget.parts(content, images, Wire::Responses))
                } else {
                    json!(content)
                };
                input.push(item);
                if !inline {
                    let last = !matches!(messages.get(i + 1), Some(Message::Tool { .. }));
                    input.extend(budget.follow_up(
                        &mut pending_images,
                        images,
                        Wire::Responses,
                        last,
                    ));
                }
            }
        }
    }
    let tool = if p.wire.custom_run {
        json!({"type":"custom","name":tool["name"],"description":tool["description"],"format":{"type":"grammar","syntax":"lark","definition":"start: SOURCE\nSOURCE: /[\\s\\S]+/"}})
    } else {
        json!({"type":"function","name":tool["name"],"description":tool["description"],"parameters":tool["parameters"],"strict":false})
    };
    let mut body = json!({"model":p.model,"store":false,"stream":true,"instructions":instructions,
        "input":input,"include":["reasoning.encrypted_content"]});
    if mode.tools_allowed() {
        body["tools"] = json!([tool,{"type":"function","name":rerun["name"],"description":rerun["description"],"parameters":rerun["parameters"],"strict":false}]);
    }
    if !p.wire.cache_key.is_empty() {
        body["prompt_cache_key"] = json!(p.wire.cache_key);
    }
    let effort = responses_effort(p, summary_tokens.is_some());
    if let Some(effort) = effort {
        body["reasoning"]["effort"] = json!(effort);
    }
    if p.wire.reasoning_summary {
        body["reasoning"]["summary"] = json!("auto");
    }
    if p.fast_requested() {
        body["service_tier"] = json!("priority");
    }
    Ok(body)
}

fn responses_effort(p: &ChatCompletions, summary: bool) -> Option<&str> {
    let requested_effort = if summary || p.thinking == Some(false) {
        "off"
    } else if p.effort == "default" && p.thinking == Some(true) {
        "medium"
    } else {
        p.effort.as_str()
    };
    match requested_effort {
        "default" => None,
        "off" | "none" | "minimal" if p.wire.provider == "xai" => None,
        "off"
            if matches!(
                p.model.as_str(),
                "gpt-6.2-sol" | "gpt-6.2-astra" | "gpt-6.1-sol" | "gpt-6-astra"
            ) =>
        {
            Some("low")
        }
        "off" => Some("none"),
        v => Some(v),
    }
}

fn family(model: &str, name: &str) -> bool {
    model == name
        || model.strip_prefix(name).is_some_and(|suffix| {
            suffix.len() == 9
                && suffix.starts_with('-')
                && suffix[1..].bytes().all(|b| b.is_ascii_digit())
        })
}

fn anthropic_capabilities(p: &ChatCompletions) -> (bool, bool, bool) {
    let is = |names: &[&str]| names.iter().any(|n| family(&p.model, n));
    let managed_family = is(&[
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-fable-5",
        "claude-fable-5-1",
        "claude-mythos-5",
        "claude-mythos-5-1",
    ]);
    let adaptive = managed_family
        || is(&[
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-sonnet-4-6",
        ]);
    let cannot_disable = is(&[
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-fable-5",
        "claude-fable-5-1",
        "claude-mythos-5",
        "claude-mythos-5-1",
    ]);
    (managed_family, adaptive, cannot_disable)
}

fn anthropic_effort(
    p: &ChatCompletions,
    summary: bool,
    adaptive: bool,
    cannot_disable: bool,
) -> Option<&str> {
    let requested_effort = if summary || p.thinking == Some(false) {
        "off"
    } else if p.effort == "default" && p.thinking == Some(true) {
        "high"
    } else {
        p.effort.as_str()
    };
    match requested_effort {
        "default" => None,
        "off" | "none" => Some(if cannot_disable { "low" } else { "off" }),
        "minimal" if adaptive => Some("low"),
        "xhigh"
            if ["claude-opus-4-6", "claude-sonnet-4-6"]
                .iter()
                .any(|n| family(&p.model, n)) =>
        {
            Some("high")
        }
        v => Some(v),
    }
}

pub(super) fn logged_effort(p: &ChatCompletions) -> &str {
    match p.wire.protocol {
        Protocol::ChatCompletions => {
            if p.thinking == Some(false) {
                "off"
            } else {
                p.effort.as_str()
            }
        }
        Protocol::Responses => responses_effort(p, false).unwrap_or("default"),
        Protocol::AnthropicMessages => {
            let (_, adaptive, cannot_disable) = anthropic_capabilities(p);
            anthropic_effort(p, false, adaptive, cannot_disable).unwrap_or("default")
        }
    }
}

fn anthropic(
    p: &ChatCompletions,
    messages: &[Message],
    tool: &Value,
    rerun: &Value,
    mode: RequestMode,
) -> Result<Value> {
    let summary_tokens = mode.summary_tokens();
    let (managed_family, adaptive, cannot_disable) = anthropic_capabilities(p);
    let effort = anthropic_effort(p, summary_tokens.is_some(), adaptive, cannot_disable);
    let managed = managed_family && effort.is_some_and(|e| e != "off");
    let ephemeral = json!({"type":"ephemeral"});
    let mut system = Vec::new();
    let mut history: Vec<Value> = Vec::new();
    let last_user = messages
        .iter()
        .rposition(|m| matches!(m, Message::User { .. } | Message::Tool { .. }));
    let mut budget = ImageBudget::new(messages, p.wire.vision);
    for (index, message) in messages.iter().enumerate() {
        let mut blocks = match message {
            Message::System { content } => {
                system.push(json!({"type":"text","text":content,"cache_control":ephemeral}));
                continue;
            }
            Message::User {
                content, images, ..
            } => budget.parts(content, images, Wire::Anthropic),
            Message::Tool {
                tool_call_id,
                content,
                images,
            } => {
                let mut block = json!({"type":"tool_result","tool_use_id":tool_call_id});
                block["content"] = if images.is_empty() {
                    json!(content)
                } else {
                    Value::Array(budget.parts(content, images, Wire::Anthropic))
                };
                vec![block]
            }
            Message::Assistant {
                content,
                tool_calls,
                continuation,
                step_effort,
                ..
            } => {
                let mut blocks = Vec::new();
                let matching = continuation.as_ref().filter(|c| p.matches(c));
                if let Some(c) = matching {
                    blocks.clone_from(&c.items);
                }
                if matching.is_none_or(|c| !c.includes_output || c.items.is_empty()) {
                    if let Some(text) = content.as_ref().filter(|t| !t.is_empty()) {
                        blocks.push(json!({"type":"text","text":text}));
                    }
                    for call in tool_calls {
                        let input: Value = serde_json::from_str(&call.function.arguments)?;
                        ensure!(input.is_object(), "invalid Anthropic tool history");
                        blocks.push(json!({"type":"tool_use","id":call.id,"name":call.function.name,"input":input}));
                    }
                }
                if blocks.is_empty() {
                    continue;
                }
                if managed {
                    let historical = step_effort
                        .as_ref()
                        .map(|value| value.effort.as_str())
                        .or_else(|| continuation.as_ref().map(|c| c.effort.as_str()))
                        .unwrap_or("high");
                    let level = if matches!(historical, "low" | "medium" | "high" | "xhigh" | "max")
                    {
                        historical
                    } else {
                        "high"
                    };
                    history.push(
                        json!({"role":"system","content":[],"output_config":{"effort":level}}),
                    );
                }
                history.push(json!({"role":"assistant","content":blocks}));
                continue;
            }
        };
        if Some(index) == last_user {
            blocks.last_mut().unwrap()["cache_control"] = ephemeral.clone();
        }
        if let Some(last) = history.last_mut().filter(|v| v["role"] == "user") {
            last["content"].as_array_mut().unwrap().extend(blocks);
        } else {
            history.push(json!({"role":"user","content":blocks}));
        }
    }
    if managed {
        history.push(json!({"role":"system","content":[],"output_config":{"effort":effort}}));
    }
    let budget = if adaptive {
        0
    } else {
        match effort {
            None | Some("off") => 0,
            Some("minimal") => 1024,
            Some("low") => 2048,
            Some("medium") => 8192,
            _ => 16384,
        }
    };
    let mut body = json!({"model":p.model,"max_tokens":summary_tokens.or(p.wire.max_output).unwrap_or(128000).max(budget + 1024).min(128000),
        "stream":true,"system":system,"messages":history});
    if mode.tools_allowed() {
        body["tools"] = json!([{"name":tool["name"],"description":tool["description"],"input_schema":tool["parameters"]},{"name":rerun["name"],"description":rerun["description"],"input_schema":rerun["parameters"],"cache_control":ephemeral}]);
    }
    if let Some(level) = effort {
        if level == "off" {
            body["thinking"] = json!({"type":"disabled"});
        } else if managed {
            body["thinking"] = json!({"type":"adaptive","display":"summarized","block_binding":{"prefix_mismatch_behavior":"drop_block"}});
            body["output_config"] = json!({"effort":"low"});
        } else if adaptive {
            body["thinking"] = json!({"type":"adaptive"});
            body["output_config"] = json!({"effort":level});
        } else {
            body["thinking"] = json!({"type":"enabled","budget_tokens":budget});
        }
    }
    Ok(body)
}

pub(super) fn normalize(item: &Value) -> Result<Value> {
    Ok(match item["type"].as_str() {
        Some("reasoning") => item.clone(),
        Some(kind @ ("function_call" | "custom_tool_call")) => {
            let key = if kind == "function_call" {
                "arguments"
            } else {
                "input"
            };
            let mut v = json!({"type":kind,"call_id":item["call_id"],"name":item["name"]});
            v[key] = item[key].clone();
            v
        }
        Some("message") => {
            let mut text = String::new();
            for part in item["content"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("invalid continuation message"))?
            {
                let key = match part["type"].as_str() {
                    Some("output_text") => "text",
                    Some("refusal") => "refusal",
                    _ => anyhow::bail!("invalid continuation content"),
                };
                text.push_str(
                    part[key]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("invalid continuation text"))?,
                );
            }
            let mut v = json!({"role":item["role"],"content":text});
            if !item["phase"].is_null() {
                v["phase"] = item["phase"].clone();
            }
            v
        }
        _ => anyhow::bail!("unknown continuation item"),
    })
}
