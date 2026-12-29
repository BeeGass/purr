//! `purr pmi`: the server that connects the ranks of an MPI program, one for each step and
//! node, running as the job's user. It speaks PMI-1 and PMI-2 on the sockets that the shepherd
//! made for the tasks, or serves PMIx through the system's `libpmix`. What it has to share
//! with other nodes goes through the shepherd to the client of the step, see [`purr_core::mpi`].
//!
//! It is a process of its own because libpmix is not ours and what it reads is a user's: if it
//! fails, only its step does.

mod helper;
mod pmix;
pub(crate) mod proto;
mod server;
mod wire;

use std::io::Write;

/// Signals that reach all processes of a job or a terminal, which are not for the server.
const IGNORED: [i32; 6] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

/// Serves one step until the shepherd closes the socket that is the standard input.
#[must_use]
pub fn main(_: Vec<String>) -> i32 {
    let served = purr_sys::signal::ignore(&IGNORED).and_then(|()| {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort thread name decoration
        let _ = rustix::thread::set_name(c"purr-pmi");
        helper::run()
    });
    match served {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "purr pmi: {e}");
            1
        }
    }
}
