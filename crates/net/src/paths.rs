//! Where the sockets are.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Overrides the directory that holds the sockets.
pub const RUN_DIR_VAR: &str = "PURR_RUN_DIR";

/// Directory used by a daemon that runs as root.
pub const SYSTEM_RUN_DIR: &str = "/run/purr";

/// Directory with the daemon's sockets, for a daemon run by the current user.
///
/// That is `$PURR_RUN_DIR` if set, `/run/purr` for root, and otherwise `purr` in the
/// user's runtime directory. Nobody else can create any of them, so whoever listens there can
/// be trusted.
pub fn own_run_dir(is_root: bool) -> PathBuf {
    if let Some(dir) = std::env::var_os(RUN_DIR_VAR).filter(|d| !d.is_empty()) {
        return dir.into();
    }
    if is_root {
        return SYSTEM_RUN_DIR.into();
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty());
    // The variable is missing in cron jobs and some remote logins, the directory is not.
    let uid = rustix::process::geteuid().as_raw();
    let runtime = runtime.map_or_else(|| format!("/run/user/{uid}").into(), PathBuf::from);
    runtime.join("purr")
}

/// How long a system daemon that is being restarted is waited for before it is taken for gone.
const GONE: Duration = Duration::from_secs(1);

/// Directory in which a command finds the sockets: `$PURR_RUN_DIR` if set, otherwise the
/// system daemon's if there is one, otherwise the user's own daemon's.
pub fn find_run_dir() -> PathBuf {
    // The same answer every time a command asks, and it waits only once.
    static SYSTEM: OnceLock<bool> = OnceLock::new();
    let own = own_run_dir(false);
    if std::env::var_os(RUN_DIR_VAR).is_some_and(|d| !d.is_empty()) {
        return own;
    }
    let system = Path::new(SYSTEM_RUN_DIR);
    if *SYSTEM.get_or_init(|| system_serves(system, &own)) {
        system.into()
    } else {
        own
    }
}

/// Whether commands turn to the system daemon with its sockets in `system`, not to the user's
/// own in `own`. A daemon that is gone for good may have left its sockets behind, which must not
/// hide the user's daemon. Systemd removes them; without it they are taken to be left over if
/// nobody listens there for a while although somebody does in the user's directory.
fn system_serves(system: &Path, own: &Path) -> bool {
    let sockets = |dir: &Path| [controller(dir), node(dir)];
    if !sockets(system).iter().any(|socket| socket.exists()) {
        return false;
    }
    let listens = |dir: &Path| {
        let answers = |socket: &PathBuf| UnixStream::connect(socket).is_ok();
        sockets(dir).iter().any(answers)
    };
    if !listens(own) {
        return true;
    }
    let until = Instant::now() + GONE;
    while !listens(system) {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// The controller's socket.
pub fn controller(run_dir: &Path) -> PathBuf {
    run_dir.join("ctl.sock")
}

/// The node daemon's socket.
pub fn node(run_dir: &Path) -> PathBuf {
    run_dir.join("node.sock")
}

/// Where a client names a node of the cluster and is connected with its daemon. Only on hosts
/// of a cluster with a key.
pub fn gate(run_dir: &Path) -> PathBuf {
    run_dir.join("gate.sock")
}

fn node_name(run_dir: &Path) -> PathBuf {
    run_dir.join("node.name")
}

/// Leaves word which node the daemon with this directory is.
pub fn set_local_node(run_dir: &Path, name: &str) -> io::Result<()> {
    std::fs::write(node_name(run_dir), name)
}

/// The node whose daemon uses this directory. Host names do not tell: a node may be called
/// something else, and one host can be several nodes.
pub fn local_node(run_dir: &Path) -> Option<String> {
    std::fs::read_to_string(node_name(run_dir)).ok()
}

/// The door to the controller of another cluster.
pub fn cluster(run_dir: &Path, name: &str) -> PathBuf {
    run_dir.join("clusters").join(format!("{name}.sock"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    /// A socket of a daemon that has gone without removing it.
    fn left_over(dir: &Path) {
        drop(UnixListener::bind(controller(dir)).unwrap());
    }

    #[test]
    fn the_sockets_of_a_daemon_that_is_gone_do_not_hide_the_users_own() {
        let system = tempfile::tempdir().unwrap();
        let own = tempfile::tempdir().unwrap();
        let (system, own) = (system.path(), own.path());
        assert!(!system_serves(system, own), "there is no system daemon");
        left_over(system);
        assert!(system_serves(system, own), "nor any of the user's");
        left_over(own);
        assert!(system_serves(system, own), "nor does that one answer");
        std::fs::remove_file(controller(own)).unwrap();
        let _mine = UnixListener::bind(controller(own)).unwrap();
        let started = Instant::now();
        assert!(!system_serves(system, own));
        assert!(started.elapsed() >= GONE, "waited for a restart");
        std::fs::remove_file(controller(system)).unwrap();
        let _theirs = UnixListener::bind(node(system)).unwrap();
        assert!(system_serves(system, own), "a node daemon is enough");
    }

    #[test]
    fn a_system_daemon_that_is_restarted_is_waited_for() {
        let system = tempfile::tempdir().unwrap();
        let own = tempfile::tempdir().unwrap();
        left_over(system.path());
        let _mine = UnixListener::bind(controller(own.path())).unwrap();
        let socket = controller(system.path());
        let back = std::thread::spawn(move || {
            std::thread::sleep(GONE / 5);
            std::fs::remove_file(&socket).unwrap();
            UnixListener::bind(&socket).unwrap()
        });
        assert!(system_serves(system.path(), own.path()));
        drop(back.join().unwrap());
    }
}
