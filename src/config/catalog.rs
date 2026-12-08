use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Responses,
    ChatCompletions,
    AnthropicMessages,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Model {
    pub id: &'static str,
    pub context_window: u64,
    pub max_output: u32,
    pub can_disable_reasoning: bool,
}
const fn model(id: &'static str, context_window: u64, can_disable_reasoning: bool) -> Model {
    Model {
        id,
        context_window,
        max_output: 128000,
        can_disable_reasoning,
    }
}
#[derive(Debug, Serialize)]
pub struct Definition {
    pub id: &'static str,
    pub name: &'static str,
    pub protocol: Protocol,
    pub base_url: &'static str,
    pub api_key_env: &'static [&'static str],
    pub default_model: &'static str,
    pub small_model: Option<&'static str>,
    pub vision: bool,
    pub custom_run: bool,
    pub models: &'static [Model],
}
pub const STARTUP_ORDER: &[&str] = &["codex", "anthropic", "openai", "deepseek", "xai"];
pub const DEFINITIONS: &[Definition] = &[
    Definition {
        id: "codex",
        name: "Codex",
        protocol: Protocol::Responses,
        base_url: "https://chatgpt.com/backend-api",
        api_key_env: &[],
        default_model: "gpt-6.2-sol",
        small_model: Some("gpt-6-luna"),
        vision: true,
        custom_run: true,
        models: &[
            model("gpt-6.2-sol", 500000, false),
            model("gpt-6.2-astra", 272000, false),
            model("gpt-6.1-terra", 500000, true),
            model("gpt-6.1-sol", 500000, false),
            model("gpt-6-astra", 272000, false),
            model("gpt-6-sol", 272000, true),
            model("gpt-6-luna", 272000, true),
            model("gpt-5.6-luna", 272000, true),
            model("gpt-5.6-sol", 272000, true),
            model("gpt-5.6-terra", 272000, true),
        ],
    },
    Definition {
        id: "chat_completions",
        name: "Chat Completions",
        protocol: Protocol::ChatCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: &["NIB_API_KEY", "DEEPSEEK_API_KEY"],
        default_model: "deepseek-flash",
        small_model: None,
        vision: false,
        custom_run: false,
        models: &[],
    },
    Definition {
        id: "openai",
        name: "OpenAI",
        protocol: Protocol::Responses,
        base_url: "https://api.openai.com/v1",
        api_key_env: &["OPENAI_API_KEY"],
        default_model: "gpt-6.2-sol",
        small_model: Some("gpt-6-luna"),
        vision: true,
        custom_run: true,
        models: &[
            model("gpt-6.2-sol", 1050000, false),
            model("gpt-6.2-astra", 1050000, false),
            model("gpt-6.1-sol", 1050000, true),
            model("gpt-6.1-terra", 1050000, true),
        ],
    },
    Definition {
        id: "anthropic",
        name: "Anthropic",
        protocol: Protocol::AnthropicMessages,
        base_url: "https://api.anthropic.com",
        api_key_env: &["ANTHROPIC_API_KEY"],
        default_model: "claude-sonnet-5-5",
        small_model: Some("claude-haiku-5-5"),
        vision: true,
        custom_run: false,
        models: &[
            model("claude-opus-5-5", 1000000, true),
            model("claude-sonnet-5-5", 1000000, true),
            model("claude-haiku-5-5", 1000000, true),
            model("claude-fable-5-1", 1000000, true),
        ],
    },
    Definition {
        id: "deepseek",
        name: "DeepSeek",
        protocol: Protocol::ChatCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: &["DEEPSEEK_API_KEY"],
        default_model: "deepseek-flash",
        small_model: Some("deepseek-flash"),
        vision: false,
        custom_run: false,
        models: &[
            model("deepseek-flash", 1000000, true),
            model("deepseek-v4-pro", 1000000, true),
        ],
    },
    Definition {
        id: "xai",
        name: "xAI",
        protocol: Protocol::Responses,
        base_url: "https://api.x.ai/v1",
        api_key_env: &["XAI_API_KEY"],
        default_model: "grok-4.7",
        small_model: None,
        vision: true,
        custom_run: false,
        models: &[
            model("grok-4.7", 500000, true),
            model("grok-4.6", 500000, true),
        ],
    },
];
pub fn definition(id: &str) -> Option<&'static Definition> {
    DEFINITIONS.iter().find(|d| d.id == id)
}
