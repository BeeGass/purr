//! Whole clusters on one machine: real daemons, real commands, real jobs.
//!
//! Needs a systemd user session, since every daemon gets a cgroup of its own; without one the
//! tests say so and do nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod harness;

mod agents;
mod clusters;
mod nodes;
mod plain;
mod reservations;
mod single;
mod upgrades;
