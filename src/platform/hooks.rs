use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Completed,
    Failed,
    Cancelled,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    AfterEdit,
    TurnEnd,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AfterEdit => "after_edit",
            Self::TurnEnd => "turn_end",
        }
    }
}

/// Explicit user-owned configuration. Execution is confined to the isolated hook adapter.
/// Serialization is for configuration handling only, not diagnostics.
#[derive(Clone, Default, Serialize)]
pub struct Hooks {
    after_edit: Vec<String>,
    turn_end: Vec<String>,
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hooks")
            .field("after_edit_count", &self.after_edit.len())
            .field("turn_end_count", &self.turn_end.len())
            .finish()
    }
}

impl<'de> Deserialize<'de> for Hooks {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Input {
            after_edit: Vec<String>,
            turn_end: Vec<String>,
        }
        // Do not propagate serde errors: unknown keys/type errors may echo input.
        let input = Input::deserialize(d)
            .map_err(|_| serde::de::Error::custom("Invalid hooks configuration"))?;
        for commands in [&input.after_edit, &input.turn_end] {
            if commands
                .iter()
                .any(|command| command.trim().is_empty() || command.contains(['\r', '\n', '\0']))
            {
                return Err(serde::de::Error::custom(
                    "Hook commands must be nonempty single-line strings",
                ));
            }
        }
        Ok(Self {
            after_edit: input.after_edit,
            turn_end: input.turn_end,
        })
    }
}

impl Hooks {
    pub fn count(&self, event: HookEvent) -> usize {
        self.commands(event).len()
    }

    /// Ordered opaque command text, only for a trusted configuration consumer.
    /// Never forward this text to a model as an executable capability.
    pub fn commands(&self, event: HookEvent) -> &[String] {
        match event {
            HookEvent::AfterEdit => &self.after_edit,
            HookEvent::TurnEnd => &self.turn_end,
        }
    }

    /// A single eligibility decision for a settled Run, not per file.
    pub fn after_edit_pending(&self, changed_files: usize, replay: bool) -> bool {
        !replay && changed_files != 0 && self.count(HookEvent::AfterEdit) != 0
    }

    /// Root TUI/ask Turns only; replay and child Sessions never qualify.
    pub fn turn_end_pending(
        &self,
        root_session: bool,
        interactive_or_ask: bool,
        replay: bool,
    ) -> bool {
        root_session && interactive_or_ask && !replay && self.count(HookEvent::TurnEnd) != 0
    }
}

#[derive(Debug, Serialize)]
pub struct HookFailure {
    pub command: String,
    pub exit_code: i32,
    pub output: String,
}
#[derive(Debug, Serialize)]
pub struct HookObservation {
    pub event: String,
    pub command: String,
    pub exit_code: i32,
    pub duration_ms: u64,
}
#[derive(Default)]
pub struct HookReport {
    pub observations: Vec<HookObservation>,
    pub failure: Option<HookFailure>,
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
fn mask(text: &str) -> String {
    crate::sandbox::redaction::mask(text, crate::sandbox::redaction::Text::Plain).into_owned()
}

impl Hooks {
    /// Only user-supplied configuration is executable here. Model-controlled
    /// changed paths are values and are shell-quoted before template expansion.
    pub fn execute(
        &self,
        paths: &crate::tools::files::WorkspacePaths,
        user_home: Option<&std::path::Path>,
        event: HookEvent,
        files: &[std::path::PathBuf],
        status: Option<TurnStatus>,
        configured_toolchain: Option<&std::path::Path>,
    ) -> HookReport {
        use std::{
            sync::atomic::AtomicBool,
            time::{Duration, Instant},
        };
        let commands = self.commands(event);
        let files = files
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>();
        let quoted = files.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
        let listed = files.join("\n");
        let env = [
            ("NIB_EVENT", event.as_str()),
            ("NIB_FILES", listed.as_str()),
            ("NIB_TURN_STATUS", status.map_or("", TurnStatus::as_str)),
        ];
        let started = Instant::now();
        let limit = Duration::from_secs(30);
        let mut report = HookReport::default();
        for template in commands {
            let command = template.replace("{files}", &quoted);
            let remaining = if event == HookEvent::TurnEnd {
                limit.saturating_sub(started.elapsed())
            } else {
                limit
            };
            let began = Instant::now();
            let result = if remaining.is_zero() {
                super::isolated::Output {
                    code: 124,
                    text: "timed out".into(),
                    timed_out: true,
                    elapsed_ms: 0,
                }
            } else {
                let toolchain = configured_toolchain
                    .map(|path| super::local_command::validated_toolchain(paths, user_home, path))
                    .transpose();
                toolchain
                    .and_then(|toolchain| {
                        super::isolated::run(
                            paths,
                            user_home,
                            &command,
                            &env,
                            remaining,
                            &AtomicBool::new(false),
                            toolchain.as_deref(),
                        )
                    })
                    .unwrap_or_else(|_| super::isolated::Output {
                        code: 1,
                        text: "Isolated hook unavailable".into(),
                        timed_out: false,
                        elapsed_ms: 0,
                    })
            };
            let command = mask(&command);
            report.observations.push(HookObservation {
                event: event.as_str().into(),
                command: command.clone(),
                exit_code: result.code,
                duration_ms: began.elapsed().as_millis() as u64,
            });
            if result.code != 0 {
                report.failure = Some(HookFailure {
                    command,
                    exit_code: result.code,
                    output: mask(&result.text),
                });
                break;
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FileConfig;

    #[test]
    fn default_off_and_event_eligibility() {
        let hooks = Hooks::default();
        assert!(!hooks.after_edit_pending(2, false));
        assert!(!hooks.turn_end_pending(true, true, false));

        let hooks = FileConfig::parse(
            "[hooks]\nafter_edit = ['first {files}', 'second']\nturn_end = ['notify']",
        )
        .unwrap()
        .hooks;
        assert_eq!(
            hooks.commands(HookEvent::AfterEdit),
            ["first {files}", "second"]
        );
        assert_eq!(hooks.count(HookEvent::TurnEnd), 1);
        assert!(!hooks.after_edit_pending(0, false));
        assert!(hooks.after_edit_pending(2, false));
        assert!(!hooks.after_edit_pending(2, true));
        assert!(hooks.turn_end_pending(true, true, false));
        assert!(!hooks.turn_end_pending(false, true, false));
        assert!(!hooks.turn_end_pending(true, false, false));
        assert!(!hooks.turn_end_pending(true, true, true));
        assert_eq!(HookEvent::AfterEdit.as_str(), "after_edit");
        assert_eq!(HookEvent::TurnEnd.as_str(), "turn_end");
        assert_eq!(TurnStatus::Completed.as_str(), "completed");
        assert_eq!(TurnStatus::Failed.as_str(), "failed");
        assert_eq!(TurnStatus::Cancelled.as_str(), "cancelled");
    }

    #[test]
    fn validates_without_echoing_configuration() {
        for invalid in [
            "[hooks]\nafter_edit = ['']",
            "[hooks]\nturn_end = ['  ']",
            "[hooks]\nafter_edit = [\"one\\ntwo\"]",
            "[hooks]\nafter_edit = [\"one\\u0000two\"]",
            "[hooks]\nafter_edit = [\"one\\rtwo\"]",
            "[hooks]\nafter_edit = 'synthetic-secret'",
            "[hooks]\nturn_end = [1]",
            "[hooks]\nsynthetic-secret = ['text']",
            "[hooks]\nturn_end = []\nturn_end = ['synthetic-secret']",
        ] {
            let error = FileConfig::parse(invalid).err().expect("invalid hook");
            assert!(!format!("{error:#}").contains("synthetic-secret"));
        }
        let hooks = FileConfig::parse("[hooks]\nafter_edit = ['synthetic-secret']")
            .unwrap()
            .hooks;
        assert_eq!(hooks.commands(HookEvent::AfterEdit), ["synthetic-secret"]);
        assert!(!format!("{hooks:?}").contains("synthetic-secret"));
    }
}
