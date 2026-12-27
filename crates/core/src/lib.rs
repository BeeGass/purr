//! The part of purr that decides: types, messages, the state machine and the scheduler.
//!
//! Nothing in this crate performs I/O, reads a clock or draws a random number, so the
//! same code runs in the controller, in the simulator and in the model checks.

pub mod acct;
pub mod bits;
pub mod cluster;
pub mod event;
pub mod format;
pub mod hostlist;
pub mod ids;
pub mod job;
pub mod jobenv;
pub mod keys;
pub mod machine;
pub mod msg;
pub mod news;
pub mod reserve;
pub mod sched;
pub mod scope;
pub mod spec;
pub mod state;
pub mod step;
mod table;
pub mod time;
pub mod view;
