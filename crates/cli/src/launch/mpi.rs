//! Which PMI the tasks of a step are offered: what `--mpi`, `SLURM_MPI_TYPE` and `MpiDefault`
//! say, and `MpiParams`.

use purr_core::mpi::Mpi;

use super::{Cmd, Environment, Halt, put};

/// The variable the node reads to know what to offer, and nested steps to do the same.
const VARIABLE: &str = "SLURM_MPI_TYPE";

/// What the configuration of this host says about `MpiDefault` and `MpiParams`.
fn configured() -> (Option<String>, Option<String>) {
    purr_conf::find().map_or((None, None), |path| purr_conf::mpi_settings(&path))
}

/// The answer of `--mpi=list`: what this host can serve.
pub(crate) fn list() -> String {
    let out = "MPI plugin types are...\n\tnone\n\tpmi2\n".to_owned();
    #[cfg(target_os = "linux")]
    if let Ok((major, _)) = purr_sys::pmix::version() {
        return format!("{out}\tpmix\nspecific pmix plugin versions available: pmix_v{major}\n");
    }
    out
}

/// The type a name stands for, or the complaint of Slurm about it.
pub(crate) fn named(cmd: Cmd, name: &str) -> Result<Mpi, Halt> {
    let lower = name.to_ascii_lowercase();
    Mpi::from_name(&lower).ok_or_else(|| {
        cmd.complain(&format!("MPI: Cannot create context for mpi/{name}"));
        cmd.complain("MPI: Unable to load any plugin");
        cmd.fail(&format!(
            "Invalid MPI type '{name}', --mpi=list for acceptable types"
        ))
    })
}

/// What the tasks are offered: what was asked for, else what the configuration says. The
/// configuration may be one that Slurm uses with a plugin of its own, so a value that is not
/// offered here costs a warning and not the command.
pub(crate) fn of(cmd: Cmd, asked: Option<Mpi>, kill: &mut Option<bool>) -> Mpi {
    let defaults = if asked.is_none() || kill.is_none() {
        purr_conf::find()
            .map(|path| purr_conf::step_settings(&path))
            .unwrap_or_default()
    } else {
        purr_conf::StepSettings::default()
    };
    kill.get_or_insert(defaults.kill_on_bad_exit);
    if let Some(mpi) = asked {
        return mpi;
    }
    let Some(name) = defaults.mpi.filter(|n| !n.is_empty()) else {
        return Mpi::None;
    };
    Mpi::from_name(&name.to_ascii_lowercase()).unwrap_or_else(|| {
        let why = format!("MpiDefault={name} is not offered; the tasks get no PMI");
        cmd.warn(&why);
        Mpi::None
    })
}

/// Writes what the node reads into the environment of the tasks.
pub(crate) fn announce(env: &mut Environment, mpi: Mpi) {
    if mpi == Mpi::None {
        env.retain(|(name, _)| name != VARIABLE);
    } else {
        put(env, VARIABLE, mpi.name());
    }
}

/// True unless `MpiParams` says that Hydra is not to be told to start its helpers through
/// `srun`.
pub(crate) fn bootstraps_hydra() -> bool {
    let params = configured().1.unwrap_or_default();
    !params.split(',').any(|p| {
        p.trim()
            .eq_ignore_ascii_case("disable_slurm_hydra_bootstrap")
    })
}
