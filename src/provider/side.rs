//! Tool-free one-shot requests. Only resolved settings cross the thread boundary.
use super::*;

impl ChatCompletions {
    pub fn side_factory(
        &self,
    ) -> impl Fn(String, &AtomicBool) -> Result<String> + Send + Sync + 'static {
        let mut wire = self.wire.clone();
        let base = self
            .endpoint
            .strip_suffix(Self::endpoint_path(&wire))
            .unwrap()
            .to_owned();
        let (key, account) = self.request_credentials();
        wire.account_id = account;
        wire.cache_key.push_str(":btw");
        let model = self.model.clone();
        let effort = self.effort.clone();
        let (thinking, deepseek, limits) = (self.thinking, self.deepseek, self.limits);
        move |question, cancel| {
            // No login refresh, shared socket, previous response or Session context.
            let mut client = Self::resolved(&base, model.clone(), key.clone(), wire.clone())?;
            client.effort.clone_from(&effort);
            client.thinking = thinking;
            client.deepseek = deepseek;
            client.limits = limits;
            let messages = [Message::User {
                content: question,
                images: vec![],
                local: Default::default(),
            }];
            let body = client.body_for(&messages, RequestMode::Query)?;
            let reply = client.complete_body(body, RequestMode::Query, &mut |_| {}, cancel)?;
            let Message::Assistant {
                content,
                tool_calls,
                ..
            } = reply.message
            else {
                bail!("Invalid reply")
            };
            ensure!(tool_calls.is_empty(), "Unexpected tool call");
            content
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("Empty reply"))
        }
    }
}
