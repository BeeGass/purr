//! Development tools built on the pure state machine and scheduler of `purr_core`.
//!
//! - [`world`]: a deterministic fault-injection simulator of a whole cluster.
//! - [`fuzz`]: extreme requests of ordinary users, fed to the controller.
//! - [`replay`]: a job history, or a synthetic workload, played under purr's scheduler
//!   and under a model of Slurm's.
//! - [`whatif`]: a job history played through the whole controller under other
//!   configurations.

pub mod fuzz;
mod network;
pub mod replay;
pub mod rng;
pub mod whatif;
pub mod world;

/// The login name of a user of the simulated host, which accounts go by.
pub(crate) fn login_name(uid: u32) -> std::sync::Arc<str> {
    match uid {
        0 => "root".into(),
        _ => format!("u{uid}").into(),
    }
}
