//! Resolve GPU ratios after script, environment and command-line precedence.

use super::{Cmd, GresReq, Halt, Key, Per, Settings, Source};

impl Settings {
    fn default_binding(&mut self, how: &str) {
        let value = self.vars.entry("SLURM_TRES_BIND").or_default();
        if !value.split('+').any(|v| v.starts_with("gres/gpu:")) {
            if !value.is_empty() {
                value.push('+');
            }
            value.push_str("gres/gpu:");
            value.push_str(how);
        }
    }

    /// Turn a GPU ratio into the task and device counts that the controller and steps share.
    pub(crate) fn gpu_counts(&mut self, cmd: Cmd) -> Result<(), Halt> {
        self.socket_counts(cmd)?;
        let requested = self.gres();
        let per_task = requested
            .iter()
            .filter(|g| g.kind == "gpu" && g.per == Per::Task)
            .try_fold(0_u32, |count, gpu| count.checked_add(gpu.count))
            .ok_or_else(|| cmd.usage("GPU count is too large"))?;
        if per_task != 0 {
            self.default_binding(&format!("per_task:{per_task}"));
        }
        if self.cpus_per_gpu.is_none() && self.ntasks_per_gpu.is_none() {
            return Ok(());
        }
        if self.cpus_per_gpu.is_some() && self.cpus_per_task.is_some() {
            return Err(cmd.usage("--cpus-per-gpu and --cpus-per-task are mutually exclusive"));
        }
        let gpus = requested.iter().filter(|g| g.kind == "gpu" && g.count != 0);
        let mut each = gpus.clone();
        let job_wide = each.any(|g| g.per == Per::Job);
        // Job-wide GPU counts are split evenly across a fixed set of nodes.
        let minimum = u32::try_from(self.nodelist.len())
            .unwrap_or(u32::MAX)
            .max(1);
        let nodes = self.nodes.map_or(minimum, |n| n.0.max(minimum));
        if job_wide && self.nodes.is_none() && self.job_id.is_none() {
            self.nodes = Some((nodes, Some(nodes)));
        }
        let Some(ratio) = self.ntasks_per_gpu else {
            if gpus.count() == 0 && self.job_id.is_none() {
                return Err(cmd.usage("--cpus-per-gpu needs a GPU request"));
            }
            return Ok(());
        };
        if self.nodes.is_some_and(|(n, max)| max != Some(n)) {
            return Err(cmd.usage("--ntasks-per-gpu cannot be used with a range of nodes"));
        }
        if self.ntasks_per_node.is_some() || gpus.clone().any(|g| g.per == Per::Task) {
            return Err(cmd.usage(
                "--ntasks-per-gpu cannot be combined with --ntasks-per-node or --gpus-per-task",
            ));
        }
        let overflow = || cmd.usage("GPU or task count is too large");
        let mut total = 0_u32;
        for gpu in gpus {
            let count = match gpu.per {
                Per::Node => gpu.count.checked_mul(nodes).ok_or_else(overflow)?,
                Per::Job if gpu.count.is_multiple_of(nodes) => gpu.count,
                Per::Job | Per::Task => {
                    return Err(cmd.usage("GPU counts must divide evenly over the requested nodes"));
                }
            };
            total = total.checked_add(count).ok_or_else(overflow)?;
        }
        if total == 0 {
            let tasks = self
                .ntasks
                .ok_or_else(|| cmd.usage("--ntasks-per-gpu needs --ntasks or a GPU request"))?;
            if !tasks.is_multiple_of(ratio) || !(tasks / ratio).is_multiple_of(nodes) {
                return Err(cmd.usage("--ntasks must make whole GPU groups on each node"));
            }
            total = tasks / ratio;
            let gpu = GresReq {
                kind: "gpu".into(),
                model: None,
                count: total,
                per: Per::Job,
            };
            self.put_gres(Key::Gpus, Source::Cli, vec![gpu]);
            self.var("SLURM_GPUS", &total.to_string());
        }
        let tasks = total.checked_mul(ratio).ok_or_else(overflow)?;
        if self.ntasks.is_some_and(|n| n != tasks) {
            return Err(cmd.usage("--ntasks does not match --ntasks-per-gpu and the GPU count"));
        }
        self.nodes = Some((nodes, Some(nodes)));
        self.ntasks = Some(tasks);
        self.ntasks_per_node = Some(tasks / nodes);
        self.var("SLURM_NTASKS", &tasks.to_string());
        self.var("SLURM_NPROCS", &tasks.to_string());
        self.default_binding(&format!("single:{ratio}"));
        Ok(())
    }

    /// Keep resource totals in the normal per-node GRES ledger. The
    /// separate socket count makes the locality requirement unambiguous.
    fn socket_counts(&mut self, cmd: Cmd) -> Result<(), Halt> {
        if self.ntasks_per_socket.is_none() && self.gpus_per_socket.is_none() {
            return Ok(());
        }
        if self.overcommit || self.gpu_sharing.is_some() {
            return Err(cmd.usage("socket placement conflicts with --overcommit or --gpu-sharing"));
        }
        if self.vars.get("SLURM_CPU_BIND").is_some_and(|v| {
            v.split(',').any(|k| {
                !matches!(
                    k,
                    "quiet"
                        | "q"
                        | "verbose"
                        | "v"
                        | "core"
                        | "cores"
                        | "thread"
                        | "threads"
                        | "sockets"
                )
            })
        }) {
            return Err(cmd.usage("socket placement requires socket, core or thread CPU binding"));
        }
        let Some((source, value)) = self.gpus_per_socket.clone() else {
            return Ok(());
        };
        if self.vars.get("SLURM_TRES_BIND").is_some_and(|v| {
            v.split('+')
                .filter_map(|part| part.strip_prefix("gres/gpu:"))
                .any(|how| !matches!(how, "closest" | "verbose,closest"))
        }) {
            return Err(cmd.usage("--gpus-per-socket permits only closest GPU binding"));
        }
        if self.job_id.is_some() {
            return Err(cmd.usage("--gpus-per-socket applies only to new allocations"));
        }
        let width = u32::from(self.node_minimum.sockets);
        if width == 0 {
            return Err(cmd.usage(
                "--gpus-per-socket requires --sockets-per-node or an explicit socket count in -B",
            ));
        }
        self.gres.retain(|g| g.0 != Key::GpusPerSocket);
        let gpu = |g: &GresReq| matches!(g.kind.as_str(), "gpu" | "shard" | "mps");
        if source == Source::Env
            && self
                .gres
                .iter()
                .any(|(_, from, list)| *from >= Source::Cli && list.iter().any(gpu))
        {
            self.gpus_per_socket = None;
            return Ok(());
        }
        if source >= Source::Cli {
            for (_, from, list) in &mut self.gres {
                if matches!(from, Source::Env | Source::Default) {
                    list.retain(|g| !gpu(g));
                }
            }
        }
        if self.ntasks_per_gpu.is_some() || self.gres().iter().any(gpu) {
            return Err(
                cmd.usage("--gpus-per-socket conflicts with other GPU counts and --ntasks-per-gpu")
            );
        }
        let invalid = || cmd.usage("invalid or overflowing --gpus-per-socket count");
        let mut groups = purr_conf::grammar::gpus(&value, Per::Node).map_err(|_| invalid())?;
        if groups.is_empty() {
            return Err(invalid());
        }
        for g in &mut groups {
            g.count = g
                .count
                .checked_mul(width)
                .filter(|n| *n > 0)
                .ok_or_else(invalid)?;
        }
        self.put_gres(Key::GpusPerSocket, source, groups);
        self.var("SLURM_GPUS_PER_SOCKET", &value);
        Ok(())
    }
}
