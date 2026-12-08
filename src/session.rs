use crate::{
    provider::{Message, Provider, ToolCall},
    sandbox,
};
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use std::collections::HashSet;

const MAX_STEPS: usize = 16;
const SYSTEM: &str = "You are nib, a focused coding assistant. Help the user understand and improve code. You can use run for pure JavaScript computations; it has no access to the host. Do not claim to have read, changed or tested workspace files. Answer directly when no Run is needed.";

pub struct Session<P> {
    provider: P,
    messages: Vec<Message>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    code: String,
}

impl<P: Provider> Session<P> {
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            messages: vec![Message::System {
                content: SYSTEM.into(),
            }],
        }
    }

    pub fn reset(&mut self) {
        self.messages.truncate(1);
    }

    pub fn turn(
        &mut self,
        prompt: String,
        mut on_run: impl FnMut(&sandbox::RunResult),
    ) -> Result<String> {
        let start = self.messages.len();
        self.messages.push(Message::User { content: prompt });
        let result = self.steps(&mut on_run);
        if result.is_err() {
            self.messages.truncate(start);
        }
        result
    }

    fn steps(&mut self, on_run: &mut impl FnMut(&sandbox::RunResult)) -> Result<String> {
        let mut seen = HashSet::new();
        for _ in 0..MAX_STEPS {
            let reply = self.provider.complete(&self.messages)?;
            let Message::Assistant {
                content,
                tool_calls,
                ..
            } = &reply.message
            else {
                bail!("expected assistant reply");
            };
            if tool_calls.is_empty() {
                ensure!(
                    reply.finish_reason == "stop",
                    "provider did not complete the answer: {}",
                    reply.finish_reason
                );
                let answer = content
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("missing assistant content"))?;
                self.messages.push(reply.message);
                return Ok(answer);
            }
            ensure!(
                reply.finish_reason == "tool_calls",
                "incomplete tool request"
            );
            ensure!(tool_calls.len() == 1, "expected one Run per Step");
            let call = tool_calls.first().unwrap();
            ensure!(
                !call.id.is_empty() && seen.insert(call.id.clone()),
                "missing or duplicate tool call ID"
            );
            let result = execute(call);
            on_run(&result);
            let message = Message::Tool {
                tool_call_id: call.id.clone(),
                content: serde_json::to_string(&result)?,
            };
            self.messages.push(reply.message);
            self.messages.push(message);
        }
        bail!("Turn reached the {MAX_STEPS}-Step limit")
    }
}

fn execute(call: &ToolCall) -> sandbox::RunResult {
    let args = if call.kind == "function" && call.function.name == "run" {
        serde_json::from_str::<RunArgs>(&call.function.arguments)
            .map_err(|_| "invalid Run arguments")
    } else {
        Err("unknown tool")
    };
    match args {
        Ok(args) => sandbox::run(&args.code),
        Err(error) => sandbox::RunResult {
            ok: false,
            logs: String::new(),
            value: None,
            error: Some(error.into()),
            truncated: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FunctionCall, Reply};

    fn answer(text: &str) -> Reply {
        Reply {
            message: Message::Assistant {
                content: Some(text.into()),
                tool_calls: vec![],
                reasoning_content: None,
            },
            finish_reason: "stop".into(),
        }
    }

    fn call(id: &str) -> Reply {
        Reply {
            message: Message::Assistant {
                content: None,
                tool_calls: vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "run".into(),
                        arguments: r#"{"code":"6 * 7"}"#.into(),
                    },
                }],
                reasoning_content: None,
            },
            finish_reason: "tool_calls".into(),
        }
    }

    struct Mock {
        replies: std::collections::VecDeque<Reply>,
    }
    impl Provider for Mock {
        fn complete(&mut self, _: &[Message]) -> Result<Reply> {
            self.replies
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("offline"))
        }
    }

    #[test]
    fn tool_result_and_history() {
        let mut session = Session::new(Mock {
            replies: [call("r1"), answer("42"), answer("still 42")].into(),
        });
        let answer = session
            .turn("calculate".into(), |r| {
                assert_eq!(r.value.as_deref(), Some("42"))
            })
            .unwrap();
        assert_eq!(answer, "42");
        assert!(
            matches!(&session.messages[3], Message::Tool { tool_call_id, content } if tool_call_id == "r1" && content.contains("42"))
        );
        session.turn("again".into(), |_| unreachable!()).unwrap();
        assert_eq!(session.messages.len(), 7);
        session.reset();
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn failed_turn_rolls_back() {
        let mut session = Session::new(Mock {
            replies: [answer("first"), call("r1")].into(),
        });
        session.turn("one".into(), |_| unreachable!()).unwrap();
        assert!(session.turn("two".into(), |_| {}).is_err());
        assert_eq!(session.messages.len(), 3);
    }

    #[test]
    fn step_limit() {
        let mut session = Session::new(Mock {
            replies: (0..MAX_STEPS).map(|i| call(&format!("r{i}"))).collect(),
        });
        assert!(
            session
                .turn("loop".into(), |_| {})
                .unwrap_err()
                .to_string()
                .contains("Step limit")
        );
        assert_eq!(session.messages.len(), 1);
    }
}
