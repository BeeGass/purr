//! Whole clusters on one machine: real daemons, real commands, real jobs.
//!
//! Needs a systemd user session, since every daemon gets a cgroup of its own; without one the
//! tests say so and do nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// These start the daemons of a cluster, which run Linux.
#![cfg(target_os = "linux")]

mod harness;

mod accounts;
mod agents;
mod clusters;
mod content;
mod exit_policy;
mod files;
mod group;
mod hint;
mod image;
mod indexed;
mod licenses;
mod mpi;
mod nodes;
mod otlp;
mod outcomes;
mod plain;
mod policy;
mod pool;
mod pressure;
mod race_flags;
mod race_latency;
mod rank_shell;
mod rerun;
mod reservations;
mod service;
mod service_lending;
mod single;
mod sockets;
mod stacks;
mod step_options;
mod steps;
mod structured;
mod sweep;
mod timeline;
mod top;
mod unified;
mod upgrades;
mod usage;
mod work;
