//! Tool-free one-shot request boundary. No provider or host actions here;
//! the Session supplies an owned, configured request implementation.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::AtomicBool;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct QueryUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub prompt_cache_hit_tokens: u64,
    pub prompt_cache_write_tokens: u64,
}
impl QueryUsage {
    pub fn add(&mut self, other: &Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.prompt_cache_hit_tokens = self
            .prompt_cache_hit_tokens
            .saturating_add(other.prompt_cache_hit_tokens);
        self.prompt_cache_write_tokens = self
            .prompt_cache_write_tokens
            .saturating_add(other.prompt_cache_write_tokens);
    }
}
pub struct QueryOutcome {
    pub result: Result<Value, String>,
    pub usage: QueryUsage,
}
impl QueryOutcome {
    /// Completed replies are billable even if validation, cancellation or
    /// persistence subsequently prevents returning a successful result.
    pub fn capture(run: impl FnOnce(&mut QueryUsage) -> anyhow::Result<Value>) -> Self {
        let mut usage = QueryUsage::default();
        let result = run(&mut usage).map_err(|error| error.to_string());
        Self { result, usage }
    }
}
pub struct AgentOutcome {
    pub session: Option<String>,
    pub fork: bool,
    pub query: QueryOutcome,
}
pub trait QueryCapability: Send + Sync {
    fn admit(&self, args: &str) -> Result<(), String>;
    fn call(&self, args: Value, cancel: &AtomicBool) -> QueryOutcome;
    fn admit_agent(&self, args: &str) -> Result<(), String>;
    fn agent(&self, id: &str, args: Value, cancel: &AtomicBool) -> AgentOutcome;
}
#[derive(Clone, Copy)]
pub struct QueryLimits {
    pub concurrency: usize,
    pub calls: usize,
    pub input_bytes: usize,
}
impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            concurrency: 4,
            calls: 100,
            input_bytes: 256 * 1024,
        }
    }
}
