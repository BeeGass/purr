//! Environments of what runs on a node.

use std::collections::BTreeMap;
use std::ffi::CString;

/// Variables that describe some job. A new job must not inherit them from the one it was
/// submitted from.
const OF_A_JOB: &[&str] = &[
    "SLURM_CONTAINER",
    "SLURM_CONTAINER_ID",
    "SLURM_ARRAY_JOB_ID",
    "SLURM_ARRAY_TASK_COUNT",
    "SLURM_ARRAY_TASK_ID",
    "SLURM_ARRAY_TASK_MAX",
    "SLURM_ARRAY_TASK_MIN",
    "SLURM_ARRAY_TASK_STEP",
    "SLURM_CPUS_PER_TASK",
    "SLURM_GPUS",
    "SLURM_GPUS_ON_NODE",
    "SLURM_JOB_ACCOUNT",
    "SLURM_JOB_DEPENDENCY",
    "SLURM_JOB_GPUS",
    "SLURM_JOB_LICENSES",
    "SLURM_JOB_QOS",
    "SLURM_MEM_PER_CPU",
    "SLURM_MEM_PER_GPU",
    "SLURM_MEM_PER_NODE",
    "SLURM_NPROCS",
    "SLURM_NTASKS",
    "SLURM_NTASKS_PER_NODE",
    "SLURM_OPEN_MODE",
    "SLURM_OVERCOMMIT",
    "SLURM_RESTART_COUNT",
    "PURR_RESUME_FROM",
    "PURR_COOPERATIVE_GUEST",
    "SLURM_SHARDS_ON_NODE",
    "SLURM_THREADS_PER_CORE",
    "SLURM_TRES_PER_TASK",
];

/// Variables that describe a step and a task, which only its own tasks may see.
const OF_A_STEP: &[&str] = &[
    "SLURM_CPU_BIND",
    "SLURM_CPU_BIND_LIST",
    "SLURM_CPU_BIND_TYPE",
    "SLURM_CPU_BIND_VERBOSE",
    "SLURM_GTIDS",
    "SLURM_LABELIO",
    "SLURM_LOCALID",
    "SLURM_NODEID",
    "SLURM_PROCID",
    "SLURM_PTY_PORT",
    "SLURM_PTY_WIN_COL",
    "SLURM_PTY_WIN_ROW",
    "SLURM_STEPID",
    "SLURM_STEP_GPUS",
    "SLURM_STEP_ID",
    "SLURM_STEP_NODELIST",
    "SLURM_STEP_NUM_NODES",
    "SLURM_STEP_NUM_TASKS",
    "SLURM_STEP_TASKS_PER_NODE",
    "SLURM_TASK_PID",
];

/// Names and values. Later settings replace earlier ones.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Env(BTreeMap<Vec<u8>, Vec<u8>>);

impl Env {
    /// Reads NUL-terminated `NAME=value` strings.
    pub(crate) fn from_block(block: &[u8]) -> Self {
        let mut env = Self::default();
        for entry in block.split(|&b| b == 0) {
            if let Some(at) = entry.iter().position(|&b| b == b'=')
                && at > 0
            {
                env.0.insert(entry[..at].to_vec(), entry[at + 1..].to_vec());
            }
        }
        env
    }

    pub(crate) fn set(&mut self, name: &str, value: impl AsRef<[u8]>) {
        self.0
            .insert(name.as_bytes().to_vec(), value.as_ref().to_vec());
    }

    pub(crate) fn extend(&mut self, vars: impl IntoIterator<Item = (String, String)>) {
        for (name, value) in vars {
            self.set(&name, value);
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&[u8]> {
        self.0.get(name.as_bytes()).map(Vec::as_slice)
    }

    pub(crate) fn unset(&mut self, name: &str) {
        self.0.remove(name.as_bytes());
    }

    /// Removes what the submitting environment says about a job, and what `srun` and `sbatch`
    /// put there for the node to act on.
    pub(crate) fn forget_job(&mut self) {
        for name in OF_A_JOB {
            self.unset(name);
        }
        self.unset("SLURM_UMASK");
        self.0.retain(|k, _| !k.starts_with(b"SLURM_RLIMIT_"));
    }

    /// Removes what describes a step or a task.
    pub(crate) fn forget_step(&mut self) {
        for name in OF_A_STEP {
            self.unset(name);
        }
    }

    /// `NAME=value` strings, and the positions of the named entries.
    pub(crate) fn strings<const N: usize>(
        &self,
        find: [&str; N],
    ) -> (Vec<CString>, [Option<usize>; N]) {
        let shim_dir =
            crate::pmi_shim::is_pmi_step(self.get("PMI_FD").is_some(), self.get("SLURM_MPI_TYPE"))
                .then(|| crate::pmi_shim::discover_for_task(self.get(crate::pmi_shim::ENV_DIR_VAR)))
                .flatten();
        let mut saw_ld = false;
        let mut at = [None; N];
        let mut out =
            Vec::with_capacity((self.0.len() + usize::from(shim_dir.is_some())).min(1 << 16));
        for (name, value) in &self.0 {
            let mut entry = name.clone();
            entry.push(b'=');
            if name == b"LD_LIBRARY_PATH"
                && let Some(dir) = &shim_dir
            {
                saw_ld = true;
                entry
                    .extend_from_slice(&crate::pmi_shim::prepend_ld_library_path(Some(value), dir));
            } else {
                entry.extend_from_slice(value);
            }
            // A NUL cannot come from a block, only from a name or value made up elsewhere.
            let Ok(entry) = CString::new(entry) else {
                continue;
            };
            for (slot, wanted) in at.iter_mut().zip(find) {
                if name == wanted.as_bytes() {
                    *slot = Some(out.len());
                }
            }
            out.push(entry);
        }
        if !saw_ld && let Some(dir) = &shim_dir {
            let mut entry = b"LD_LIBRARY_PATH=".to_vec();
            entry.extend_from_slice(&crate::pmi_shim::prepend_ld_library_path(None, dir));
            if let Ok(entry) = CString::new(entry) {
                for (slot, wanted) in at.iter_mut().zip(find) {
                    if wanted == "LD_LIBRARY_PATH" {
                        *slot = Some(out.len());
                    }
                }
                out.push(entry);
            }
        }
        (out, at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_read_and_written() {
        let env = Env::from_block(b"A=1\0B=x=y\0=bad\0NOVALUE\0C=\0A=2\0\0");
        assert_eq!(env.get("A"), Some(&b"2"[..]));
        assert_eq!(env.get("B"), Some(&b"x=y"[..]));
        assert_eq!(env.get("C"), Some(&b""[..]));
        assert_eq!(env.get("NOVALUE"), None);
        let (strings, [b, missing]) = env.strings(["B", "Z"]);
        assert_eq!(strings.len(), 3);
        assert_eq!(strings[b.unwrap()].as_bytes(), b"B=x=y");
        assert_eq!(missing, None);
    }

    #[test]
    fn another_job_is_forgotten() {
        let mut env = Env::from_block(
            b"SLURM_MEM_PER_NODE=1\0SLURM_RLIMIT_CORE=0\0SLURM_STEP_ID=3\0SLURM_JOB_ID=9\0HOME=/h\0",
        );
        env.forget_job();
        assert_eq!(env.get("SLURM_MEM_PER_NODE"), None);
        assert_eq!(env.get("SLURM_RLIMIT_CORE"), None);
        assert!(env.get("SLURM_STEP_ID").is_some() && env.get("HOME").is_some());
        env.forget_step();
        assert_eq!(env.get("SLURM_STEP_ID"), None);
    }
}
