//! A resident, import-free WebAssembly validator or an isolated local RPC client.

use std::io::{self, BufRead, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use purr_plugin::policy::{ALLOW, MAX_LINE, Packet, REFUSE, filter, policy_decision};
use rustix::process::{Resource, Rlimit, geteuid, getrlimit, setrlimit};
use wasmi::{Config, Engine, Linker, Module, Store, StoreLimitsBuilder, Val};

#[cfg(test)]
mod tests;

const MODULE_BYTES: u64 = 512 << 10;
const FUEL: u64 = 100_000;
type Result<T> = std::result::Result<T, &'static str>;

/// These limits are local to the helper. Never raise an inherited limit.
fn restrict() -> Result<()> {
    rustix::thread::set_no_new_privs(true).map_err(|_| "no_new_privs failed")?;
    for (which, cap) in [
        (Resource::Core, 0),
        (Resource::Nofile, 32),
        (Resource::As, 192 << 20),
    ] {
        let current = getrlimit(which).current.unwrap_or(cap).min(cap);
        let limit = Rlimit {
            current: Some(current),
            maximum: Some(current),
        };
        setrlimit(which, limit).map_err(|_| "cannot bound runner resources")?;
    }
    Ok(())
}

struct Wasm {
    engine: Engine,
    module: Module,
}

impl Wasm {
    fn load(path: &Path) -> Result<Self> {
        purr_plugin::trust::check(path, &[geteuid().as_raw()], &[])
            .map_err(|_| "untrusted policy file")?;
        let file = std::fs::File::options()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                    .bits()
                    .cast_signed(),
            )
            .open(path)
            .map_err(|_| "cannot open policy")?;
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= MODULE_BYTES)
        {
            return Err("expected a bounded regular file");
        }
        let mut bytes = Vec::new();
        file.take(MODULE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "cannot read policy")?;
        Self::compile(&bytes)
    }

    fn compile(bytes: &[u8]) -> Result<Self> {
        if bytes.len() as u64 > MODULE_BYTES || !bytes.starts_with(b"\0asm") {
            return Err("invalid policy binary");
        }
        let mut config = Config::default();
        config
            .consume_fuel(true)
            .set_max_recursion_depth(64)
            .set_max_stack_height(256 << 10)
            .wasm_multi_memory(false)
            .floats(false);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, bytes).map_err(|_| "invalid policy module")?;
        if module.imports().next().is_some() {
            return Err("all module imports are forbidden");
        }
        Ok(Self { engine, module })
    }

    /// Compile once, instantiate afresh for each decision. Start functions
    /// and the decision share the same fuel. The linker has no host imports.
    fn decide(&self, packet: Packet) -> Result<bool> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(1 << 20)
            .instances(1)
            .memories(1)
            .tables(1)
            .table_elements(256)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(&self.engine, limits);
        store.limiter(|state| state);
        store.set_fuel(FUEL).map_err(|_| "cannot set policy fuel")?;
        let linker = Linker::new(&self.engine);
        let instance = linker
            .instantiate_and_start(&mut store, &self.module)
            .map_err(|_| "policy could not start")?;
        let func = instance
            .get_func(&store, "purr_policy_v1")
            .ok_or("missing policy export")?;
        let mut output = [Val::I32(-1)];
        func.call(&mut store, &packet.0.map(Val::I64), &mut output)
            .map_err(|_| "policy trapped or has the wrong signature")?;
        match output {
            [Val::I32(n)] => policy_decision(n).ok_or("invalid policy decision"),
            _ => Err("invalid policy decision"),
        }
    }
}

/// One fresh stream per request. Verify the socket and the credentials of
/// the connected peer before writing any of the projected fields.
fn exchange(path: &Path, packet: Packet) -> Result<bool> {
    let me = geteuid().as_raw();
    let trusted = |uid| uid == me || uid == 0;
    if !path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err("invalid policy socket path");
    }
    for parent in path.ancestors().skip(1) {
        let m = std::fs::symlink_metadata(parent).map_err(|_| "inaccessible socket directory")?;
        if !m.is_dir() || !trusted(m.uid()) || m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0 {
            return Err("untrusted socket directory");
        }
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|_| "missing policy socket")?;
    if !metadata.file_type().is_socket() || !trusted(metadata.uid()) || metadata.mode() & 0o022 != 0
    {
        return Err("untrusted policy socket");
    }
    let mut socket = UnixStream::connect(path).map_err(|_| "policy connection failed")?;
    let peer = rustix::net::sockopt::socket_peercred(&socket).map_err(|_| "unknown policy peer")?;
    if peer.uid.as_raw() != metadata.uid() {
        return Err("policy peer does not own its endpoint");
    }
    let deadline = Some(Duration::from_secs(5));
    socket
        .set_read_timeout(deadline)
        .and_then(|()| socket.set_write_timeout(deadline))
        .map_err(|_| "cannot bound policy stream")?;
    writeln!(socket, "{}", packet.line())
        .and_then(|()| socket.shutdown(Shutdown::Write))
        .map_err(|_| "cannot write policy query")?;
    let mut bytes = Vec::new();
    socket
        .take(3)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read policy response")?;
    match bytes.as_slice() {
        [byte, b'\n'] => {
            policy_decision(i32::from(*byte) - i32::from(b'0')).ok_or("invalid policy response")
        }
        _ => Err("invalid policy response"),
    }
}

fn serve(
    input: impl BufRead,
    output: impl Write,
    mut decide: impl FnMut(Packet) -> Result<bool>,
) -> Result<()> {
    framed(input, output, MAX_LINE, |line| {
        let packet = Packet::read(line).ok_or("invalid policy question")?;
        Ok(if decide(packet)? { ALLOW } else { REFUSE }.to_owned())
    })
}

fn framed(
    input: impl BufRead,
    mut output: impl Write,
    max: usize,
    mut reply: impl FnMut(&str) -> Result<String>,
) -> Result<()> {
    let mut input = input;
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let length = input
            .by_ref()
            .take(max as u64)
            .read_until(b'\n', &mut bytes)
            .map_err(|_| "cannot read policy input")?;
        if length == 0 {
            return Ok(());
        }
        if bytes.pop() != Some(b'\n') {
            return Err("unterminated or oversized question");
        }
        let answer = reply(std::str::from_utf8(&bytes).map_err(|_| "invalid input encoding")?)?;
        writeln!(output, "{answer}")
            .and_then(|()| output.flush())
            .map_err(|_| "cannot write decision")?;
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [marker, kind, path] = args.as_slice() else {
        return Err("expected mode and path");
    };
    if marker != "--purr-policy-v1" {
        return Err("unknown policy version");
    }
    let path = PathBuf::from(path);
    restrict()?;
    let input = io::stdin().lock();
    let output = io::stdout().lock();
    if kind == "wasm" || kind == "filter" {
        // Module loading and validation count against the first deadline.
        let mut module = None;
        let mut decide = |packet| {
            let loaded = match &mut module {
                Some(loaded) => loaded,
                none => none.insert(Wasm::load(&path)?),
            };
            loaded.decide(packet)
        };
        if kind == "filter" {
            framed(input, output, filter::LIMIT, |line| {
                filter::Batch::read(line)
                    .ok_or("invalid candidate batch")?
                    .answer(&mut decide)
            })
        } else {
            serve(input, output, decide)
        }
    } else if kind == "socket" {
        serve(input, output, |packet| exchange(&path, packet))
    } else {
        Err("unsupported policy mode")
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("purr-policy: {why}");
            ExitCode::FAILURE
        }
    }
}
