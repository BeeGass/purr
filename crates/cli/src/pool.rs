//! A private client owns every slot. A slot is an independently scheduled
//! job, never a daemon running tasks as the submitter on the login host.

mod adapter;
mod slot;
mod wire;

use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use purr_core::pool::Tenant;

use crate::args::Args;
use crate::json::Json;
use slot::Slot;

const CMD: &str = "purr pool";
const MAX_LINE: usize = 256 << 10;
const MAX_OUTPUT: usize = 1 << 20;
const USAGE: &str = "\
Usage: purr pool [OPTIONS] -- PROGRAM [ARG ...]
  --slots N            number of scheduled workers (1 to 64, default 1)
  --partition NAME     partition for all worker jobs
  --cpus N --mem SIZE  resources per worker
  --gpus N             GPUs per worker
  --time LIMIT         finite job limit per worker (default 10m)
  --startup DURATION   time to wait for a new worker (default 60s)
  --timeout DURATION   maximum per request including cleanup (default 30s)
  --sandbox            one private overlay and temporary filesystem per request
  --tenant NAME        one fresh protected tenant job per request, no reuse
  --backend            PROGRAM implements the warm request protocol
  --reuse N            trusted backend calls per job (default 1, incompatible
                       with --sandbox when greater than one)
One UTF-8 request per input line. The ready event and results are JSON lines.
Use --sandbox or --tenant for ordinary commands. See docs/pools.md for the protocol.
";

struct Config {
    slots: usize,
    reuse: u32,
    sandbox: bool,
    protected: Option<String>,
    backend: bool,
    startup: Duration,
    timeout: Duration,
    resources: Vec<String>,
    argv: Vec<String>,
}

fn parse(args: &[String]) -> Result<Config, String> {
    let at = args
        .iter()
        .position(|s| s == "--")
        .ok_or("supply the command after --")?;
    let fields = "slots= partition= cpus= mem= gpus= time= startup= timeout= sandbox: tenant= backend: reuse= account= qos=";
    let set = Args::read(CMD, fields, args[..at].to_vec(), &[]).map_err(|e| match e {
        crate::Stop::Fail(text) | crate::Stop::Print(text) => text,
    })?;
    let argv = args[at + 1..].to_vec();
    if !set.operands.is_empty() || argv.first().is_none_or(String::is_empty) {
        return Err("expected pool options and -- PROGRAM".into());
    }
    let number = |key: &str, default: u32, max: u32| {
        set.get(key)
            .map_or(Some(default), |n| n.parse::<u32>().ok())
            .filter(|n| (1..=max).contains(n))
            .ok_or_else(|| format!("--{key} takes a number from 1 to {max}"))
    };
    let duration = |key: &str, default| {
        set.get(key)
            .map_or(Some(default), purr_conf::grammar::seconds)
            .filter(|s| (1..=86400).contains(s))
            .map(Duration::from_secs)
            .ok_or_else(|| format!("--{key} needs a time between 1s and 24h"))
    };
    let backend = set.has("backend");
    let sandbox = set.has("sandbox");
    let reuse = number("reuse", 1, 100_000)?;
    let protected = set.get("tenant").map(str::to_owned);
    if let Some(policy) = &protected
        && (!purr_core::tenant::name(policy)
            || sandbox
            || backend
            || reuse != 1
            || set.get("gpus").is_some())
    {
        return Err("--tenant needs a valid policy name and disposable CPU workers without --backend or --sandbox".into());
    }
    if !backend && !sandbox && protected.is_none() {
        return Err(
            "ordinary commands require --sandbox, trusted protocol workers use --backend".into(),
        );
    }
    if sandbox && reuse > 1 {
        return Err("a sandbox may only be used once".into());
    }
    let mut resources = Vec::new();
    if let Some(policy) = &protected {
        resources.extend([format!("--tenant={policy}"), "--export=NIL".into()]);
    }
    for (key, flag) in [
        ("partition", "partition"),
        ("account", "account"),
        ("qos", "qos"),
        ("gpus", "gpus"),
        ("cpus", "cpus-per-task"),
        ("mem", "mem"),
    ] {
        if let Some(value) = set.get(key) {
            if value.is_empty() {
                return Err(format!("--{key} needs a value"));
            }
            resources.push(format!("--{flag}={value}"));
        }
    }
    let time = set.get("time").unwrap_or("10m");
    let span = purr_conf::grammar::duration(time).map_err(|e| e.to_string())?;
    if span.is_unlimited() || span.0 <= 0 {
        return Err("pool workers require a finite positive time limit".into());
    }
    resources.push(format!("--time={time}"));
    Ok(Config {
        slots: number("slots", 1, 64)? as usize,
        reuse,
        sandbox,
        protected,
        backend,
        startup: duration("startup", 60)?,
        timeout: duration("timeout", 30)?,
        resources,
        argv,
    })
}

struct Call {
    id: u64,
    payload: Vec<u8>,
}

impl Drop for Call {
    fn drop(&mut self) {
        zeroize_vec(&mut self.payload);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKind {
    Cold,
    Warm,
    Replacement,
}

impl SlotKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
            Self::Replacement => "replacement",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PhaseTimes {
    launch: u128,
    call: u128,
    reset: u128,
    shutdown: u128,
}

/// Overwrites sensitive buffer contents with zeroes, emits a compiler barrier,
/// and issues a `SeqCst` fence so dropped request/response/token buffers do not
/// retain prior contents in process memory.
pub(super) fn zeroize_bytes(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(buf);
    std::sync::atomic::fence(Ordering::SeqCst);
}

/// Zeroizes a byte vector's active contents before clearing it.
pub(super) fn zeroize_vec(buf: &mut Vec<u8>) {
    zeroize_bytes(buf);
    buf.clear();
}

/// Zeroizes a `String`'s backing bytes before clearing it.
pub(super) fn zeroize_string(text: &mut String) {
    let mut bytes = std::mem::take(text).into_bytes();
    zeroize_bytes(&mut bytes);
}

struct Pool {
    config: Config,
    tenant: Mutex<Option<Tenant>>,
    eof: AtomicBool,
    failed: AtomicBool,
    replacement_failures: AtomicU64,
}

#[test]
fn protected_workers_have_a_single_allocation_and_a_fixed_policy() {
    let read = |s: &str| parse(&s.split_whitespace().map(str::to_owned).collect::<Vec<_>>());
    let opts = read("--tenant lab --partition secure -- tool").unwrap();
    assert_eq!(opts.protected.as_deref(), Some("lab"));
    assert!(opts.resources.contains(&"--export=NIL".into()));
    for option in ["--backend", "--sandbox", "--reuse 2", "--gpus 1"] {
        assert!(read(&format!("--tenant lab {option} -- worker")).is_err());
    }
    assert!(read("--tenant ../alias -- tool").is_err());
}

#[test]
fn worker_timeouts_preserve_seconds_and_accept_explicit_units() -> Result<(), String> {
    let configuration = |timeout: &str| {
        parse(
            &[
                "--backend",
                "--startup=1m30s",
                "--timeout",
                timeout,
                "--",
                "worker",
            ]
            .map(str::to_owned),
        )
    };
    for value in ["90", "1m30s", "1.5m"] {
        let cfg = configuration(value)?;
        assert_eq!(cfg.startup, Duration::from_secs(90));
        assert_eq!(cfg.timeout, cfg.startup);
    }
    assert!(configuration("0").is_err());
    assert!(configuration("24h1s").is_err());
    Ok(())
}

fn print(line: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    output.write_all(line.as_bytes())?;
    output.flush()
}

impl Pool {
    fn worker(
        &self,
        index: usize,
        ready: mpsc::Sender<Result<(), String>>,
        jobs: &Mutex<mpsc::Receiver<Call>>,
    ) -> Result<(), String> {
        let initial_launch = Instant::now();
        let mut slot = match Slot::launch(self) {
            Ok(slot) => Some((slot, SlotKind::Cold, initial_launch.elapsed().as_micros())),
            Err(e) => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort startup error notification; receiver may already be dropped
                let _ = ready.send(Err(e.clone()));
                return Err(e);
            }
        };
        ready.send(Ok(())).map_err(|_| "startup cancelled")?;
        drop(ready);
        loop {
            let received = jobs.lock().map_err(|_| "pool queue unavailable")?.recv();
            let Ok(call) = received else {
                if let Some((healthy, _, _)) = slot {
                    healthy.shutdown(Instant::now() + self.config.timeout)?;
                }
                return Ok(());
            };
            let started = Instant::now();
            let mut job = None;
            let mut slot_kind = SlotKind::Cold;
            let mut phases = PhaseTimes::default();
            let result = (|| {
                let (mut current, kind, launch_us) = match slot.take() {
                    Some((worker, kind, launch_us)) if worker.live()? => (worker, kind, launch_us),
                    _ => {
                        let launch_start = Instant::now();
                        let worker = Slot::launch(self)?;
                        (
                            worker,
                            SlotKind::Replacement,
                            launch_start.elapsed().as_micros(),
                        )
                    }
                };
                slot_kind = kind;
                phases.launch = launch_us;
                job = Some(current.run.job);
                let deadline = Instant::now() + self.config.timeout;
                let (code, data, keep) = current.call(self, &call, deadline, &mut phases)?;
                if keep {
                    slot = Some((current, SlotKind::Warm, 0));
                } else {
                    let shutdown_start = Instant::now();
                    let shut = current.shutdown(deadline);
                    phases.shutdown = shutdown_start.elapsed().as_micros();
                    shut?;
                }
                Ok::<_, String>((code, data))
            })();
            let mut secret_data = None;
            let mut line = Json::compact(|j| {
                j.str("event", if result.is_ok() { "result" } else { "failed" });
                j.raw("id", call.id);
                j.raw("slot", index);
                j.str("slot_kind", slot_kind.as_str());
                if let Some(job) = job {
                    j.raw("job", job);
                }
                j.raw("elapsed_us", started.elapsed().as_micros());
                j.raw("launch_us", phases.launch);
                j.raw("call_us", phases.call);
                j.raw("reset_us", phases.reset);
                j.raw("shutdown_us", phases.shutdown);
                match result {
                    Ok((code, data)) => {
                        self.failed.fetch_or(code != 0, Ordering::Relaxed);
                        j.raw("code", code);
                        j.str("data", &data);
                        secret_data = Some(data);
                    }
                    Err(e) => {
                        self.failed.store(true, Ordering::Relaxed);
                        j.str("error", &e);
                    }
                }
            });
            if let Some(mut data) = secret_data {
                zeroize_string(&mut data);
            }
            drop(call);
            let printed = print(&line);
            zeroize_string(&mut line);
            printed.map_err(|e| e.to_string())?;
            if slot.is_none() && !self.eof.load(Ordering::Acquire) {
                // Replacement never replays the failed call. If the site
                // refuses an idle replacement, record and emit the failure so
                // the next call can try again.
                let launch_start = Instant::now();
                match Slot::launch(self) {
                    Ok(next) => {
                        slot = Some((
                            next,
                            SlotKind::Replacement,
                            launch_start.elapsed().as_micros(),
                        ));
                    }
                    Err(err) => {
                        let count = self.replacement_failures.fetch_add(1, Ordering::Relaxed) + 1;
                        crate::complain!(CMD, "slot {index} replacement failed (#{count}): {err}");
                        let event = Json::compact(|j| {
                            j.str("event", "replacement_failed");
                            j.raw("slot", index);
                            j.str("slot_kind", SlotKind::Replacement.as_str());
                            j.raw("launch_us", launch_start.elapsed().as_micros());
                            j.raw("replacement_failures", count);
                            j.str("error", &err);
                        });
                        print(&event).map_err(|e| e.to_string())?;
                    }
                }
            }
        }
    }

    fn serve(&self) -> Result<i32, String> {
        std::thread::scope(|threads| {
            let start = Instant::now();
            let (announce, ready) = mpsc::channel();
            let (send, recv) = mpsc::sync_channel(self.config.slots);
            let jobs = Arc::new(Mutex::new(recv));
            let mut workers = Vec::new();
            for index in 0..self.config.slots {
                let sender = announce.clone();
                let jobs = Arc::clone(&jobs);
                workers.push(threads.spawn(move || self.worker(index, sender, &jobs)));
            }
            // A failed output pipe can stop every worker. A full input queue
            // must then wake its sender with a disconnect instead of blocking.
            drop(jobs);
            drop(announce);
            let read = (|| {
                for _ in 0..self.config.slots {
                    ready.recv().map_err(|_| "a worker left before startup")??;
                }
                print(&Json::compact(|j| {
                    j.str("event", "ready");
                    j.raw("slots", self.config.slots);
                    j.raw("startup_us", start.elapsed().as_micros());
                }))
                .map_err(|e| e.to_string())?;
                let mut input = io::stdin().lock();
                let mut id = 0_u64;
                while let Some(payload) = read_request(&mut input)? {
                    id = id.checked_add(1).ok_or("request counter exhausted")?;
                    send.send(Call { id, payload })
                        .map_err(|_| "workers unavailable")?;
                }
                Ok::<_, String>(())
            })();
            self.eof.store(true, Ordering::Release);
            drop(send);
            for worker in workers {
                worker.join().map_err(|_| "a pool worker failed")??;
            }
            read?;
            Ok(i32::from(self.failed.load(Ordering::Relaxed)))
        })
    }
}

fn read_request(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    let n = reader
        .take(MAX_LINE as u64 + 2)
        .read_until(b'\n', &mut bytes)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.len() > MAX_LINE || std::str::from_utf8(&bytes).is_err() {
        return Err("expected a UTF-8 request of at most 256 KiB".into());
    }
    Ok(Some(bytes))
}

fn start(args: &[String]) -> Result<i32, String> {
    let config = parse(args)?;
    if ["SLURM_JOB_ID", "SLURM_JOBID", "SRUN_JOBID", "SRUN_JOB_ID"]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        return Err("start a pool outside any allocation so each slot gets its own job".into());
    }
    let pool = Pool {
        config,
        tenant: Mutex::default(),
        eof: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        replacement_failures: AtomicU64::new(0),
    };
    pool.serve()
}

/// Run a private warm pool or its internal worker adapter.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            crate::emit(USAGE);
            return 0;
        }
        Some("_worker") => return adapter::run(&args[1..]),
        Some("_launch") => return adapter::launch(&args[1..]),
        _ => {}
    }
    start(args).map_or_else(
        |e| {
            crate::complain!(CMD, "{e}");
            1
        },
        crate::agent::structured::application_exit,
    )
}
