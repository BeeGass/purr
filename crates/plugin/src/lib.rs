//! What a plugin of purr is told and answers, and how it is run. A plugin is a program of the
//! site: it reads one line of JSON and writes one; see `docs/design/plugins.md`.
//!
//! The controller keeps its plugins running and talks to them without waiting for them
//! (`purr-ctld`); the commands and the nodes start one for each question, which is what
//! [`run`] is for.

pub mod answer;
pub mod json;
pub mod listing;
pub mod policy;
pub mod run;
pub mod spank_bridge;
pub mod trust;

pub use answer::Answer;
pub use json::Value;

/// The version of the protocol, the `purr` member of every question.
pub const VERSION: i64 = 1;

/// A question about `hook` with these members after the version and the hook.
#[must_use]
pub fn question(
    hook: purr_core::plugin::Hook,
    members: impl IntoIterator<Item = (&'static str, Value)>,
) -> Value {
    let head = [("purr", Value::Int(VERSION)), ("hook", hook.name().into())];
    Value::object(head.into_iter().chain(members))
}
