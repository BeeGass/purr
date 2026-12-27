//! The few raw system calls purr needs beyond what `rustix` wraps safely, and what Linux and
//! macOS each do in their own way.
//!
//! This is the only crate that may contain `unsafe` code. Every block holds one operation
//! and says why it is sound; everything exported is safe to call.
//!
//! Jobs run on Linux, so what runs them is only there.

#[cfg(target_os = "linux")]
pub mod bpf;
#[cfg(target_os = "macos")]
pub mod kqueue;
pub mod localtime;
#[cfg(target_os = "linux")]
pub mod nvml;
pub mod os;
#[cfg(target_os = "linux")]
pub mod process;
#[cfg(target_os = "linux")]
mod prolog;
pub mod signal;
#[cfg(target_os = "linux")]
pub mod spawn;
pub mod terminal;
pub mod user;
#[cfg(target_os = "linux")]
pub mod view;
