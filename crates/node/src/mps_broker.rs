//! Optional site broker for an already provisioned R620+ MPS v3 service.
//! No daemon starts it automatically. See docs/mps-broker.md for prerequisites.

mod driver;
mod group;
mod options;
mod session;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use purr_net::poll::{Poller, Waker};

use group::Group;
use options::Options;
use session::Open;

/// Usage for the explicit, privileged command.
pub const HELP: &str = "\
usage: purr mps-broker --socket PATH --pipes DIR --cgroups DIR
       --uid UID --percent N --memory-mib MIB --max-busy N
       --card /dev/nvidiaN,GPU-UUID,SERVER,SLOT[,SLOT...] [--card ...]
       [--control /usr/bin/nvidia-cuda-mps-control] [--smi /usr/bin/nvidia-smi]
Serve one pre-provisioned GPU pool in the foreground as root. Requires a
dedicated MPS v3 named server and unshared static SM partitions per device.
SIGTERM stops admission and fences active leases. See docs/mps-broker.md.
";

fn err(s: &str) -> io::Error {
    io::Error::other(s)
}

#[derive(Clone)]
struct Device {
    path: PathBuf,
    uuid: String,
    server: String,
    slots: Vec<String>,
}

struct Card {
    site: Arc<Options>,
    device: Device,
    id: (u32, u32),
    pipes: PathBuf,
    server_pid: u64,
}

struct Claim {
    card: (u32, u32),
    slot: String,
    group: PathBuf,
    namespace: String,
}

#[derive(Default)]
struct Service {
    cards: BTreeMap<(u32, u32), Card>,
    claims: Mutex<BTreeMap<u64, Claim>>,
    stop: AtomicBool,
    fault: AtomicBool,
}

impl Service {
    fn failed(&self) {
        self.fault.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
    }
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// A crash leaves an operator-visible interlock, even if a different
/// listener address is used next time. Remove only files this process made.
struct Marker {
    path: PathBuf,
    handle: File,
    retain: bool,
}

impl Marker {
    fn new(device: &Device) -> io::Result<Self> {
        let path = Path::new("/run").join(format!("purr-mps-{}.lease", device.uuid));
        let handle = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let mut marker = Self {
            path,
            handle,
            retain: false,
        };
        writeln!(
            marker.handle,
            "pid {} server {}",
            std::process::id(),
            device.server
        )?;
        marker.handle.sync_all()?;
        Ok(marker)
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        if !self.retain
            && let Ok(ours) = self.handle.metadata()
            && fs::symlink_metadata(&self.path)
                .is_ok_and(|m| (m.dev(), m.ino()) == (ours.dev(), ours.ino()))
        {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort lease marker cleanup in Drop
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn prepare(site: Arc<Options>) -> io::Result<(Service, Vec<Marker>)> {
    let mut service = Service::default();
    let mut markers = Vec::new();
    if !rustix::process::geteuid().is_root() {
        return Err(err("root is required"));
    }
    for path in [&site.control, &site.smi] {
        purr_plugin::trust::check(path, &[], &[]).map_err(io::Error::other)?;
        if fs::metadata(path)?.mode() & 0o111 == 0 {
            return Err(err("management program is not executable"));
        }
    }
    group::trusted_dir(&site.root)?;
    group::trusted_dir(Path::new(&site.settings.pipes))?;
    let mut seen = BTreeSet::new();
    for device in &site.devices {
        let id =
            crate::gpu::numbers(&device.path).ok_or_else(|| err("missing character device"))?;
        if !seen.insert(id) {
            return Err(err("duplicate device number"));
        }
        let pipes = Path::new(&site.settings.pipes).join(format!("{}-{}", id.0, id.1));
        group::trusted_dir(&pipes)?;
        group::verify_socket(&pipes.join("control"))?;
        markers.push(Marker::new(device)?);
        let mut card = Card {
            site: Arc::clone(&site),
            device: device.clone(),
            id,
            pipes,
            server_pid: 0,
        };
        card.server_pid = card.preflight()?;
        service.cards.insert(id, card);
    }
    Ok((service, markers))
}

fn listen(site: &Options, service: &Arc<Service>, stop: &Waker) -> io::Result<()> {
    let socket = Path::new(&site.settings.broker);
    let parent = socket
        .parent()
        .ok_or_else(|| err("missing socket directory"))?;
    group::trusted_dir(parent)?;
    let listener = UnixListener::bind(socket)?;
    let made = fs::symlink_metadata(socket)?;
    let serve = (|| {
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let poller = Poller::new()?;
        poller.add(&listener, 1, false)?;
        poller.add(stop, 2, false)?;
        let mut ready = Vec::new();
        let limit = service
            .cards
            .values()
            .map(|card| card.device.slots.len())
            .sum::<usize>()
            + 4;
        let mut workers = Vec::<std::thread::JoinHandle<()>>::new();
        let result = (|| {
            while !service.stopping() {
                poller.wait(Some(Duration::from_millis(100)), &mut ready)?;
                for event in &ready {
                    if event.token == 2 {
                        return Ok(());
                    }
                    if event.token != 1 {
                        continue;
                    }
                    for _ in 0..32 {
                        let stream = match listener.accept() {
                            Ok((s, _)) => s,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(e) => return Err(e),
                        };
                        if workers.len() >= limit
                            || group::authenticate(&stream, &site.root).is_err()
                        {
                            continue;
                        }
                        let broker = Arc::clone(service);
                        let worker = std::thread::Builder::new().name("mps-lease".into()).spawn(
                            move || {
                                if let Err(e) = session::serve(&broker, stream) {
                                    eprintln!("purr mps-broker: {e}");
                                }
                            },
                        )?;
                        workers.push(worker);
                    }
                }
                let mut i = 0;
                while i < workers.len() {
                    if workers[i].is_finished() {
                        if workers.swap_remove(i).join().is_err() {
                            service.failed();
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            Ok(())
        })();
        service.stop.store(true, Ordering::Release);
        for worker in workers {
            if worker.join().is_err() {
                service.failed();
            }
        }
        result
    })();
    if fs::symlink_metadata(socket).is_ok_and(|m| (m.dev(), m.ino()) == (made.dev(), made.ino())) {
        fs::remove_file(socket)?;
    }
    serve
}

fn start(args: &[String]) -> io::Result<()> {
    let site = Arc::new(options::parse(args)?);
    let stop = Waker::new()?;
    purr_sys::signal::watch(&[libc::SIGTERM, libc::SIGINT], stop.writer())?;
    let (ready, mut locks) = prepare(Arc::clone(&site))?;
    let service = Arc::new(ready);
    for lock in &mut locks {
        lock.retain = true;
    }
    let result = listen(&site, &service, &stop);
    if service.fault.load(Ordering::Acquire) || !service.claims.lock().is_ok_and(|c| c.is_empty()) {
        return Err(err(
            "GPU cleanup is unconfirmed, retaining interlocks for operator review",
        ));
    }
    for lock in &mut locks {
        lock.retain = false;
    }
    result
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves daemon CLI Result<_, String> contract
/// Serve managed leases until explicitly stopped or enforcement fails.
///
/// # Errors
/// Invalid configuration, an unavailable prerequisite or uncertain cleanup.
pub fn run(args: &[String]) -> Result<(), String> {
    start(args).map_err(|e| format!("MPS broker: {e}"))
}
