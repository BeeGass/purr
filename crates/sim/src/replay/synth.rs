//! Workloads of other kinds of sites: more nodes, wide parallel jobs, long queues, many
//! or few users. Users matter to a first-come scheduler mostly through how alike and how
//! bunched their jobs are, so a submission is a batch of like jobs sent at once: large
//! batches stand for few busy users, single jobs for many.
//!
//! Sizes and run times are drawn from each site's classes, run times log-uniformly, and
//! the limit a user asks for overstates the run time, rounded up to a habitual value.
//! Submissions follow a daily rhythm until the offered load reaches the site's target.

use super::{Cluster, Job, Workload};
use crate::rng::Rng;

/// A kind of job.
struct Class {
    /// Share of submissions.
    weight: u32,
    /// Node counts and their weights.
    nodes: &'static [(u32, u32)],
    /// Hardware threads on each node and their weights; zero means all of them.
    cpus: &'static [(u32, u32)],
    /// CPUs are for each GPU rather than for each node.
    per_gpu: bool,
    /// Memory for each CPU in MB.
    mem_per_cpu: u64,
    /// GPUs on each node and their weights.
    gpus: &'static [(u32, u32)],
    /// Shortest and longest run time in seconds.
    runtime: (u32, u32),
    /// Fewest and most jobs in a submission.
    batch: (u32, u32),
}

/// A kind of site.
pub struct Site {
    /// Its name on the command line.
    pub name: &'static str,
    /// What it is like.
    pub about: &'static str,
    /// The machines, as [`Cluster::add`] reads them.
    machines: &'static str,
    classes: &'static [Class],
    /// Days of submissions.
    pub days: u32,
    /// Offered load as a share of what runs out first.
    pub load: f64,
    gpu_bound: bool,
}

const NO_GPU: &[(u32, u32)] = &[(0, 1)];
const ONE_NODE: &[(u32, u32)] = &[(1, 1)];
const WHOLE: &[(u32, u32)] = &[(0, 1)];

/// The sites there are.
pub const SITES: [Site; 4] = [
    Site {
        name: "capability",
        about: "128 nodes of 64 cores, wide parallel jobs",
        machines: "128x64x1,mem=256G",
        days: 14,
        load: 0.85,
        gpu_bound: false,
        classes: &[
            Class {
                weight: 40,
                nodes: ONE_NODE,
                cpus: &[(1, 3), (4, 2), (16, 2), (64, 3)],
                per_gpu: false,
                mem_per_cpu: 2000,
                gpus: NO_GPU,
                runtime: (60, 14_400),
                batch: (1, 20),
            },
            Class {
                weight: 45,
                nodes: &[(2, 30), (4, 30), (8, 25), (16, 15)],
                cpus: WHOLE,
                per_gpu: false,
                mem_per_cpu: 3000,
                gpus: NO_GPU,
                runtime: (600, 43_200),
                batch: (1, 4),
            },
            Class {
                weight: 14,
                nodes: &[(32, 7), (48, 1), (64, 2)],
                cpus: WHOLE,
                per_gpu: false,
                mem_per_cpu: 3000,
                gpus: NO_GPU,
                runtime: (1800, 43_200),
                batch: (1, 2),
            },
            Class {
                weight: 1,
                nodes: &[(96, 1), (128, 1)],
                cpus: WHOLE,
                per_gpu: false,
                mem_per_cpu: 3000,
                gpus: NO_GPU,
                runtime: (1800, 14_400),
                batch: (1, 1),
            },
        ],
    },
    Site {
        name: "throughput",
        about: "64 nodes of 32 cores, many small jobs in large batches, a long queue",
        machines: "64x32x1,mem=192G",
        days: 1,
        load: 0.95,
        gpu_bound: false,
        classes: &[
            Class {
                weight: 75,
                nodes: ONE_NODE,
                cpus: &[(1, 7), (4, 2), (8, 1)],
                per_gpu: false,
                mem_per_cpu: 4000,
                gpus: NO_GPU,
                runtime: (30, 7200),
                batch: (20, 600),
            },
            Class {
                weight: 20,
                nodes: ONE_NODE,
                cpus: &[(16, 1), (32, 1)],
                per_gpu: false,
                mem_per_cpu: 4000,
                gpus: NO_GPU,
                runtime: (600, 86_400),
                batch: (1, 10),
            },
            Class {
                weight: 5,
                nodes: &[(2, 3), (4, 1)],
                cpus: WHOLE,
                per_gpu: false,
                mem_per_cpu: 4000,
                gpus: NO_GPU,
                runtime: (600, 43_200),
                batch: (1, 1),
            },
        ],
    },
    Site {
        name: "gpu-lab",
        about: "16 nodes of 64 cores and 8 GPUs, few users",
        machines: "16x64x2,mem=1000G,gpus=8",
        days: 14,
        load: 0.9,
        gpu_bound: true,
        classes: &[
            Class {
                weight: 70,
                nodes: ONE_NODE,
                cpus: &[(8, 1)],
                per_gpu: true,
                mem_per_cpu: 7000,
                gpus: &[(1, 50), (2, 20), (4, 15), (8, 15)],
                runtime: (120, 172_800),
                batch: (1, 8),
            },
            Class {
                weight: 5,
                nodes: &[(2, 7), (4, 3)],
                cpus: &[(64, 1)],
                per_gpu: false,
                mem_per_cpu: 7000,
                gpus: &[(8, 1)],
                runtime: (3600, 172_800),
                batch: (1, 1),
            },
            Class {
                weight: 25,
                nodes: ONE_NODE,
                cpus: &[(2, 1), (4, 1), (8, 1), (16, 1)],
                per_gpu: false,
                mem_per_cpu: 4000,
                gpus: NO_GPU,
                runtime: (60, 14_400),
                batch: (1, 10),
            },
        ],
    },
    Site {
        name: "campus",
        about: "200 nodes of 24 cores, hundreds of users, short and long jobs",
        machines: "200x24x2,mem=128G",
        days: 5,
        load: 0.8,
        gpu_bound: false,
        classes: &[
            Class {
                weight: 55,
                nodes: ONE_NODE,
                cpus: &[(1, 10), (2, 4), (4, 3), (12, 2), (48, 1)],
                per_gpu: false,
                mem_per_cpu: 2000,
                gpus: NO_GPU,
                runtime: (10, 3600),
                batch: (1, 5),
            },
            Class {
                weight: 35,
                nodes: ONE_NODE,
                cpus: &[(1, 1), (8, 1), (24, 1), (48, 1)],
                per_gpu: false,
                mem_per_cpu: 2500,
                gpus: NO_GPU,
                runtime: (3600, 86_400),
                batch: (1, 10),
            },
            Class {
                weight: 10,
                nodes: &[(2, 4), (4, 3), (8, 2), (16, 1)],
                cpus: WHOLE,
                per_gpu: false,
                mem_per_cpu: 2500,
                gpus: NO_GPU,
                runtime: (600, 86_400),
                batch: (1, 1),
            },
        ],
    },
];

/// Limits users habitually ask for, in seconds.
const WALLTIMES: [u32; 13] = [
    300, 600, 1800, 3600, 7200, 14_400, 28_800, 43_200, 86_400, 172_800, 259_200, 432_000, 604_800,
];

/// Submissions for each hour of the day, relative to each other.
const RHYTHM: [u32; 24] = [
    3, 2, 2, 2, 2, 3, 4, 6, 9, 10, 10, 9, 8, 10, 10, 10, 9, 8, 7, 6, 6, 5, 4, 3,
];

/// The first instant of a synthetic history.
const EPOCH: i64 = 1_000_000;

fn log_uniform(rng: &mut Rng, (low, high): (u32, u32)) -> u32 {
    let u = rng.below(1 << 20) as f64 / f64::from(1_u32 << 20);
    let v = f64::from(low) * (f64::from(high) / f64::from(low)).powf(u);
    (v.round() as u32).clamp(low, high)
}

fn weighted(rng: &mut Rng, choices: &[(u32, u32)]) -> u32 {
    let weights: Vec<u32> = choices.iter().map(|c| c.1).collect();
    choices[rng.weighted(&weights)].0
}

impl Site {
    /// The site's machines.
    #[must_use]
    pub fn cluster(&self) -> Cluster {
        let mut cluster = Cluster::default();
        // The descriptions above are well formed, which a test checks.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=static SITES specs are validated by every_site_can_run_its_own_jobs test
        let _ = cluster.add(self.machines);
        cluster
    }

    /// A history of this site with the given days and load.
    #[must_use]
    pub fn workload(&self, seed: u64, days: u32, load: f64) -> Workload {
        let mut rng = Rng::new(seed);
        let cluster = self.cluster();
        let groups = cluster.nodes();
        let Some(node) = groups.first().copied() else {
            return Workload::default();
        };
        let units: u64 = if self.gpu_bound {
            groups.iter().map(|g| u64::from(g.gpus)).sum()
        } else {
            cluster.cores()
        };
        let target = load * units as f64 * f64::from(days) * 86_400.0;
        let weights: Vec<u32> = self.classes.iter().map(|c| c.weight).collect();
        let mut offered = 0.0;
        let mut jobs = Vec::new();
        while offered < target {
            let class = &self.classes[rng.weighted(&weights)];
            let nodes = weighted(&mut rng, class.nodes);
            let gpus = weighted(&mut rng, class.gpus);
            let mut cpus = weighted(&mut rng, class.cpus);
            if class.per_gpu {
                cpus *= gpus.max(1);
            }
            let threads = node.cores * node.threads;
            let cpus = if cpus == 0 {
                threads
            } else {
                cpus.min(threads)
            };
            let mem_mb = (u64::from(cpus) * class.mem_per_cpu).min(node.mem_mb);
            let typical = log_uniform(&mut rng, class.runtime);
            let slack = if rng.percent(10) {
                105
            } else {
                100 + rng.below(300)
            };
            let wanted = u64::from(typical) * slack / 100;
            let limit = (WALLTIMES.iter())
                .find(|w| u64::from(**w) >= wanted)
                .copied()
                .unwrap_or(WALLTIMES[WALLTIMES.len() - 1]);
            let day = i64::from(rng.below(u64::from(days)) as u32);
            let hour = rng.weighted(&RHYTHM) as i64;
            let at = EPOCH + day * 86_400 + hour * 3600 + rng.range(0, 3599);
            for i in 0..log_uniform(&mut rng, class.batch) {
                let runtime = if rng.percent(4) {
                    limit
                } else {
                    let spread = 60 + rng.below(81);
                    ((u64::from(typical) * spread / 100) as u32).clamp(1, limit)
                };
                let each = if self.gpu_bound {
                    u64::from(gpus)
                } else {
                    u64::from(cpus.div_ceil(node.threads))
                };
                offered += (u64::from(nodes) * each) as f64 * f64::from(runtime);
                let submitted = at + i64::from(i / 50);
                jobs.push(Job {
                    id: (jobs.len() + 1).to_string(),
                    submitted,
                    eligible: submitted,
                    nodes,
                    cpus,
                    mem_mb,
                    gpus,
                    limit: i64::from(limit),
                    runtime: i64::from(runtime),
                    ..Job::default()
                });
            }
        }
        let mut workload = Workload {
            jobs,
            skipped: Vec::new(),
        };
        workload.order();
        workload
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_site_can_run_its_own_jobs() {
        for site in &SITES {
            let cluster = site.cluster();
            assert!(!cluster.groups.is_empty(), "{}", site.name);
            let work = site.workload(1, 1, 0.5);
            assert_ne!(work.jobs.len(), 0);
            for job in &work.jobs {
                assert!(cluster.fits(job), "{}: {job:?}", site.name);
                assert!(job.runtime <= job.limit);
            }
        }
    }
}
