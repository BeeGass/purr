//! What a configuration says about MPI, without reading the rest of it: `srun` asks for
//! every command it runs, so a file that says nothing about MPI is not taken apart.

use std::io::Read;
use std::path::Path;

use crate::syntax::Source;

/// Files are read whole; nothing sensible is larger.
const MAX_FILE: u64 = 16 << 20;

/// `MpiDefault` and `MpiParams` of the configuration at `path`. Nothing if the file cannot
/// be read: the commands that need the whole of it say what is wrong with it.
#[must_use]
pub fn mpi_settings(path: &Path) -> (Option<String>, Option<String>) {
    let site = step_settings(path);
    (site.mpi, site.params)
}

/// Site defaults for step launch on this login host.
#[derive(Debug, Default)]
pub struct StepSettings {
    /// Name of the MPI bootstrap plugin.
    pub mpi: Option<String>,
    /// Comma-separated bootstrap parameters.
    pub params: Option<String>,
    /// End other tasks on failure unless the client explicitly overrides it.
    pub kill_on_bad_exit: bool,
}

/// Read only the launch defaults, honoring includes and unified configuration.
#[must_use]
pub fn step_settings(path: &Path) -> StepSettings {
    let lines = match crate::unified::read(path) {
        Ok(Some(mut doc)) => doc.take("slurm.conf"),
        Ok(None) if speaks_of_mpi(path) => {
            let mut source = Source::new(path.parent().unwrap_or(Path::new(".")));
            if source.read(path).is_err() {
                return StepSettings::default();
            }
            source.take()
        }
        _ => return StepSettings::default(),
    };
    let mut site = StepSettings::default();
    for (key, value) in lines.into_iter().flat_map(|line| line.pairs) {
        if key.eq_ignore_ascii_case("MpiDefault") {
            site.mpi = Some(value);
        } else if key.eq_ignore_ascii_case("MpiParams") {
            site.params = Some(value);
        } else if key.eq_ignore_ascii_case("KillOnBadExit") {
            site.kill_on_bad_exit =
                matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
        }
    }
    site
}

/// True if a line that is no comment could say something about MPI, or includes a file that
/// could.
fn speaks_of_mpi(path: &Path) -> bool {
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(MAX_FILE).read_to_end(&mut bytes));
    if read.is_err() {
        return false;
    }
    bytes.split(|&b| b == b'\n').any(|line| {
        let line = line.trim_ascii_start();
        let line = line.split(|&b| b == b'#').next().unwrap_or_default();
        let mpi = line.windows(3).any(|w| w.eq_ignore_ascii_case(b"mpi"));
        let include = line
            .get(..7)
            .is_some_and(|w| w.eq_ignore_ascii_case(b"include"));
        mpi || include
            || line
                .windows(13)
                .any(|w| w.eq_ignore_ascii_case(b"KillOnBadExit"))
    })
}
