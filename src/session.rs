use crate::{
    provider::{Message, Provider, StreamEvent, ToolCall, Usage},
    sandbox,
};
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const MAX_STEPS: usize = 16;
const SYSTEM: &str = "You are nib, a focused coding assistant. Help the user understand and improve code. You can use run for pure JavaScript computations; it has no access to the host. Do not claim to have read, changed or tested workspace files. Answer directly when no Run is needed.";

pub struct Session<P> {
    provider: P,
    messages: Vec<Message>,
}

#[derive(Default)]
pub struct TurnStats {
    pub usage: Usage,
    pub steps: usize,
}

pub enum SessionEvent<'a> {
    Step(usize),
    Stream(StreamEvent),
    RunStart(&'a str),
    RunEnd(&'a sandbox::RunResult),
    Usage(&'a Usage),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    code: String,
    // Removed per-Run effort scheduling remains inert for legacy callers.
    #[serde(default, rename = "effort")]
    _effort: Option<serde_json::Value>,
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
        cancel: &Arc<AtomicBool>,
        stats: &mut TurnStats,
        mut on_event: impl FnMut(SessionEvent<'_>),
    ) -> Result<String> {
        *stats = TurnStats::default();
        let mut committed = self.messages.len();
        self.messages.push(Message::User { content: prompt });
        let result = self.steps(cancel, stats, &mut committed, &mut on_event);
        if result.is_err() {
            self.messages.truncate(committed);
        }
        result
    }

    fn steps(
        &mut self,
        cancel: &Arc<AtomicBool>,
        stats: &mut TurnStats,
        committed: &mut usize,
        on_event: &mut impl FnMut(SessionEvent<'_>),
    ) -> Result<String> {
        let mut seen = HashSet::new();
        for n in 1..=MAX_STEPS {
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            on_event(SessionEvent::Step(n));
            let reply = self.provider.complete(
                &self.messages,
                &mut |event| on_event(SessionEvent::Stream(event)),
                cancel,
            )?;
            stats.usage.prompt_tokens = stats
                .usage
                .prompt_tokens
                .saturating_add(reply.usage.prompt_tokens);
            stats.usage.completion_tokens = stats
                .usage
                .completion_tokens
                .saturating_add(reply.usage.completion_tokens);
            stats.usage.prompt_cache_hit_tokens = stats
                .usage
                .prompt_cache_hit_tokens
                .saturating_add(reply.usage.prompt_cache_hit_tokens);
            stats.usage.prompt_cache_write_tokens = stats
                .usage
                .prompt_cache_write_tokens
                .saturating_add(reply.usage.prompt_cache_write_tokens);
            on_event(SessionEvent::Usage(&stats.usage));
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
                *committed = self.messages.len();
                stats.steps += 1;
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
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            if let Ok(args) = serde_json::from_str::<RunArgs>(&call.function.arguments) {
                on_event(SessionEvent::RunStart(&args.code));
            }
            let result = execute(call, cancel.clone());
            on_event(SessionEvent::RunEnd(&result));
            let message = Message::Tool {
                tool_call_id: call.id.clone(),
                content: serde_json::to_string(&result)?,
            };
            self.messages.push(reply.message);
            self.messages.push(message);
            *committed = self.messages.len();
            stats.steps += 1;
        }
        bail!("Turn reached the {MAX_STEPS}-Step limit")
    }
}

fn execute(call: &ToolCall, cancel: Arc<AtomicBool>) -> sandbox::RunResult {
    let args = if call.kind == "function" && call.function.name == "run" {
        serde_json::from_str::<RunArgs>(&call.function.arguments)
            .map_err(|_| "invalid Run arguments")
    } else {
        Err("unknown tool")
    };
    match args {
        Ok(args) => sandbox::run(&args.code, cancel).preview(),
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
            usage: Usage::default(),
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
            usage: Usage::default(),
        }
    }

    struct Mock {
        replies: std::collections::VecDeque<Reply>,
    }
    impl Provider for Mock {
        fn complete(
            &mut self,
            _: &[Message],
            _: &mut dyn FnMut(StreamEvent),
            _: &AtomicBool,
        ) -> Result<Reply> {
            self.replies
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("offline"))
        }
    }

    fn turn(
        session: &mut Session<Mock>,
        prompt: &str,
        mut on_run: impl FnMut(&sandbox::RunResult),
    ) -> Result<String> {
        session.turn(
            prompt.into(),
            &Arc::new(AtomicBool::new(false)),
            &mut TurnStats::default(),
            |event| {
                if let SessionEvent::RunEnd(result) = event {
                    on_run(result);
                }
            },
        )
    }

    #[test]
    fn tool_result_and_history() {
        let mut session = Session::new(Mock {
            replies: [call("r1"), answer("42"), answer("still 42")].into(),
        });
        let answer = turn(&mut session, "calculate", |r| {
            assert_eq!(r.value.as_deref(), Some("42"))
        })
        .unwrap();
        assert_eq!(answer, "42");
        assert!(
            matches!(&session.messages[3], Message::Tool { tool_call_id, content } if tool_call_id == "r1" && content.contains("42"))
        );
        turn(&mut session, "again", |_| unreachable!()).unwrap();
        assert_eq!(session.messages.len(), 7);
        session.reset();
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn failed_turn_retains_completed_steps() {
        let mut session = Session::new(Mock {
            replies: [answer("first"), call("r1")].into(),
        });
        turn(&mut session, "one", |_| unreachable!()).unwrap();
        assert!(turn(&mut session, "two", |_| {}).is_err());
        assert_eq!(session.messages.len(), 6);
        assert!(matches!(
            session.messages.last(),
            Some(Message::Tool { .. })
        ));
        assert!(turn(&mut session, "three", |_| {}).is_err());
        assert_eq!(session.messages.len(), 6);
    }

    #[test]
    fn step_limit() {
        let mut session = Session::new(Mock {
            replies: (0..MAX_STEPS).map(|i| call(&format!("r{i}"))).collect(),
        });
        assert!(
            turn(&mut session, "loop", |_| {})
                .unwrap_err()
                .to_string()
                .contains("Step limit")
        );
        assert_eq!(session.messages.len(), 2 + 2 * MAX_STEPS);
    }
}
