//! The few raw system calls purr needs beyond what `rustix` wraps safely.
//!
//! This is the only crate that may contain `unsafe` code. Every block holds one operation
//! and says why it is sound; everything exported is safe to call.

pub mod bpf;
pub mod localtime;
pub mod nvml;
pub mod process;
mod prolog;
pub mod signal;
pub mod spawn;
pub mod terminal;
pub mod user;
pub mod view;
