//! `purr rest`, also by the name `slurmrestd`: Slurm's REST interface over HTTP/1.1, and what
//! happens in the cluster as server-sent events.
//!
//! The server keeps nothing from one request to the next. Each goes to the controller as
//! whoever sent it, with their token or with the identity the kernel gives for the other end
//! of a Unix socket, and is answered with the documents of `--json`. TLS is left to a proxy in
//! front of it (docs/design/access.md).

mod accounting;
mod auth;
mod events;
mod history;
mod jobs;
mod objects;
mod openapi;
mod options;
mod reply;
mod route;
mod serve;
mod submit;
mod values;
mod yaml;

/// Runs the server and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    match options::parse(args, &env) {
        Ok(options) if options.spec => {
            crate::emit(&openapi::document());
            0
        }
        Ok(options) => serve::serve(options),
        Err(stop) => stop.report(),
    }
}
