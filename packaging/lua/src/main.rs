//! A site policy runs in this process, never inside the controller or a client.

mod interpreter;

use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use purr_core::plugin::Hook;
use purr_plugin::{Answer, VERSION, Value, trust};
use rustix::process::{Resource, Rlimit, getegid, geteuid, getrlimit, setrlimit};

const SCRIPT: u64 = 4 << 20;
const QUESTION: u64 = 16 << 20;

fn script(path: &Path) -> Result<Vec<u8>, String> {
    trust::check(path, &[geteuid().as_raw()], &[0, getegid().as_raw()])?;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(SCRIPT + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > SCRIPT {
        return Err("site script exceeds 4 MiB".into());
    }
    Ok(bytes)
}

fn hook(kind: &str, value: &Value) -> Result<Hook, String> {
    if value.get("purr").and_then(Value::as_int) != Some(VERSION) {
        return Err("wrong plugin protocol version".into());
    }
    let name = value.get("hook").and_then(Value::as_str);
    let hook = name
        .and_then(Hook::named)
        .ok_or("missing or unknown hook")?;
    if !(kind == "job_submit" && hook.in_controller() || kind == "cli_filter" && hook.in_command())
    {
        return Err(format!("{} cannot run for {kind}", hook.name()));
    }
    Ok(hook)
}

fn serve(kind: &str, path: &str) -> Result<(), String> {
    // Neither the interpreter nor a large input may grow the helper without bound.
    let limit = getrlimit(Resource::As);
    let ceiling = (256 << 20).min(limit.current.unwrap_or(u64::MAX));
    let cap = Rlimit {
        current: Some(ceiling),
        maximum: Some(ceiling),
    };
    setrlimit(Resource::As, cap).map_err(|e| e.to_string())?;
    let bytes = script(Path::new(path))?;
    let mut lua = interpreter::Lua::new(kind, path, &bytes)?;
    let (mut input, mut output) = (io::stdin().lock(), io::stdout().lock());
    let mut line = String::new();
    loop {
        line.clear();
        let read = input
            .by_ref()
            .take(QUESTION + 1)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if read == 0 {
            return Ok(());
        }
        if read as u64 > QUESTION {
            return Err("plugin question exceeds 16 MiB".into());
        }
        let value = Value::parse(&line)?;
        let hook = hook(kind, &value)?;
        let reply = match lua.call(&value) {
            Ok(answer) => answer,
            Err(why) if hook != Hook::CliSubmitted => {
                // A broken invocation must neither accept this request nor leave
                // its partially changed globals for the next one.
                let brief = &why[..why.floor_char_boundary(1024)];
                eprintln!("purr-lua: {brief:?}");
                lua = interpreter::Lua::new(kind, path, &bytes)?;
                r#"{"refuse":"site Lua callback failed"}"#.to_owned()
            }
            Err(why) => return Err(why),
        };
        if reply.len() > 1 << 20 || reply.contains(['\n', '\r']) {
            return Err("answer must fit on one line of at most 1 MiB".into());
        }
        Answer::read(&reply, hook)?;
        writeln!(output, "{reply}")
            .and_then(|()| output.flush())
            .map_err(|e| e.to_string())?;
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [kind, path] if matches!(kind.as_str(), "job_submit" | "cli_filter") => serve(kind, path),
        _ => Err("usage: purr-lua job_submit|cli_filter /path/to/script.lua".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let brief = &e[..e.floor_char_boundary(1024)];
            eprintln!("purr-lua: {brief:?}");
            ExitCode::FAILURE
        }
    }
}
