//! One function for each figure. All of them are as wide as a page of GitHub.

mod checks;
mod durability;
mod footprint;
mod gpu;
mod latency;
pub(crate) mod release;
mod scheduler;
mod throughput;

pub(crate) use checks::checks;
pub(crate) use durability::durability;
pub(crate) use footprint::footprint;
pub(crate) use gpu::gpu;
pub(crate) use latency::latency;
pub(crate) use scheduler::scheduler;
pub(crate) use throughput::{archived_throughput, throughput};

const WIDTH: f64 = 880.0;

/// The systems of `bench/compare.sh`, with the names that readers know them by.
const SYSTEMS: [(&str, &str); 3] = [
    ("purr", "purr"),
    ("tuned", "Slurm, tuned"),
    ("slurm", "Slurm, default"),
];
