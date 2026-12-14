//! Explicit platform authority, isolated local developer commands and user-configured hooks.
mod hooks;
mod isolated;
pub(crate) mod local_command;
#[cfg(target_os = "macos")]
mod macos;
pub use local_command::available as local_process_available;
mod policy;
mod process;
pub use policy::{explicit_roots, workspace_root_allowed};

pub use hooks::{HookEvent, HookFailure, HookObservation, HookReport, Hooks, TurnStatus};
pub use process::{Fixture, FixtureOwner, ProcessError, ProcessOutcome, Workspace};
