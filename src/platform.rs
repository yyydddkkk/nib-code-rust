//! Host-side platform contracts. No Run bindings or general command dispatch.
mod hooks;
mod process;

pub use hooks::{HookEvent, Hooks, TurnStatus};
pub use process::{Fixture, FixtureOwner, ProcessError, ProcessOutcome, Workspace};
