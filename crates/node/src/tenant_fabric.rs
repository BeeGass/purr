//! Root-only adapter for the tenant policy callback. Each reserved UID has
//! a point-to-point veth pair in two private network namespaces. The host
//! namespace never contains an endpoint. The gateway must already exist.
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use purr_net::json::{Value, parse};

use crate::spool;

const ENTER: &str = "/usr/bin/nsenter";
const IP: &str = "/usr/sbin/ip";
const NFT: &str = "/usr/sbin/nft";
const SS: &str = "/usr/bin/ss";

/// Controller-provided arguments follow a fixed, trusted site configuration.
pub const HELP: &str = "\
Usage: purr tenant-fabric --runtime DIR --gateway NAME --uids FIRST:COUNT
       --network BASE --tcp PORT[,PORT...] --identity DOMAIN/POLICY OPERATION ...
Called only by the tenant policy wrapper. BASE must be a private IPv4 /16
network address. NAME identifies an existing, trusted network namespace.
See docs/tenant-isolation.md for gateway setup, expiry and recovery.
";

fn bad(reason: &str) -> io::Error {
    io::Error::other(reason)
}

struct Request<'a> {
    runtime: &'a Path,
    gateway: &'a str,
    token: &'a str,
    uid: u32,
    expiry: u64,
    namespace: &'a str,
    host: Ipv4Addr,
    job: Ipv4Addr,
    run: (u32, u32),
    ports: BTreeSet<u16>,
    action: &'a str,
}

fn number(s: &str) -> io::Result<u32> {
    s.parse().map_err(io::Error::other)
}

impl<'a> Request<'a> {
    fn decode(args: &'a [String]) -> io::Result<Self> {
        let [
            runtime_flag,
            dir,
            gateway_flag,
            gateway,
            uid_flag,
            ids,
            subnet_flag,
            network,
            ports_flag,
            tcp,
            domain_flag,
            identity,
            action,
            token,
            uri,
            uid,
            end,
            fabric,
            namespace,
            cert,
        ] = args
        else {
            return Err(bad(HELP));
        };
        if [
            runtime_flag,
            gateway_flag,
            uid_flag,
            subnet_flag,
            ports_flag,
            domain_flag,
        ]
        .map(String::as_str)
            != [
                "--runtime",
                "--gateway",
                "--uids",
                "--network",
                "--tcp",
                "--identity",
            ]
            || !matches!(action.as_str(), "activate" | "revoke")
            || (action == "revoke") != (namespace == "-")
            || gateway != fabric
            || !purr_core::equipment::name(gateway)
            || token.len() != 32
            || !token.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(bad("invalid tenant gateway request"));
        }
        let (domain, policy) = identity.split_once('/').ok_or_else(|| bad(HELP))?;
        let prefix = format!("spiffe://{domain}/purr/{policy}/job/");
        let tail = uri
            .strip_prefix(&prefix)
            .ok_or_else(|| bad("wrong tenant trust domain or policy"))?;
        let fields: Vec<_> = tail.split('/').collect();
        if !matches!(&fields[..], [job,"attempt",attempt,"node",node,serial]
            if *serial == token && number(job).is_ok() && number(attempt).is_ok() && number(node).is_ok())
        {
            return Err(bad("identity does not match the lease"));
        }
        let uid = number(uid)?;
        let (base, count) = ids.split_once(':').ok_or_else(|| bad(HELP))?;
        let (base, count) = (number(base)?, number(count)?);
        let slot = purr_core::tenant::network_slot(base, count, uid)
            .ok_or_else(|| bad("identity outside provisioned UID range"))?;
        let subnet = network.parse::<Ipv4Addr>().map_err(io::Error::other)?;
        if !subnet.is_private() || u32::from(subnet) & 0xffff != 0 {
            return Err(bad("gateway network must be a private /16 base"));
        }
        let offset = u32::from(subnet) + slot;
        let ports = tcp
            .split(',')
            .map(str::parse::<u16>)
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(io::Error::other)?;
        if ports.is_empty() || ports.len() > 64 || ports.contains(&0) {
            return Err(bad("expected 1 to 64 nonzero ports"));
        }
        let runtime = Path::new(dir);
        if runtime.join(format!("lease-{token}/svid.pem")) != Path::new(cert) {
            return Err(bad("certificate is outside the assigned lease"));
        }
        Ok(Self {
            runtime,
            gateway,
            token,
            uid,
            expiry: end.parse().map_err(io::Error::other)?,
            namespace,
            job: (offset + 2).into(),
            run: (number(fields[0])?, number(fields[2])?),
            host: (offset + 1).into(),
            ports,
            action,
        })
    }

    fn lock(&self) -> io::Result<File> {
        let m = fs::metadata(self.runtime)?;
        if !rustix::process::geteuid().is_root()
            || !self.runtime.is_absolute()
            || !m.is_dir()
            || m.uid() != 0
            || m.mode() & 0o077 != 0
            || self.runtime.canonicalize()? != self.runtime
            || rustix::fs::statfs(self.runtime)?.f_type != libc::TMPFS_MAGIC
        {
            return Err(bad(
                "tenant network runtime must be a root-only directory on tmpfs",
            ));
        }
        let path = self.runtime.join(format!("fabric-lock-{}", self.uid));
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        purr_plugin::trust::check(&path, &[], &[]).map_err(io::Error::other)?;
        lock.lock()?;
        Ok(lock)
    }

    fn valid_until(&self) -> io::Result<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        // Charge the full callback timeout up front. No successful activation
        // can grant traffic beyond the configured end by spending time in setup.
        purr_core::tenant::network_ttl(now, self.expiry)
            .ok_or_else(|| bad("invalid or expired gateway lease"))
    }

    fn live(&self) -> io::Result<()> {
        let uid = self.runtime.join(format!("uid-{}", self.uid));
        let files = self.runtime.join(format!("lease-{}", self.token));
        if fs::read_to_string(uid)? != self.token
            || !files.join("key.pem").is_file()
            || !files.join("svid.pem").is_file()
        {
            return Err(bad("tenant lease is no longer current"));
        }
        Ok(())
    }

    fn record(&self) -> PathBuf {
        self.runtime.join(format!("fabric-{}", self.uid))
    }

    fn name(&self) -> String {
        format!("pu{}", self.uid)
    }

    fn rules(&self, ttl: u64) -> String {
        let allowed = self
            .ports
            .iter()
            .map(|p| format!("{p} timeout {ttl}ms"))
            .collect::<Vec<_>>()
            .join(", ");
        let (peer, local) = (self.host, self.job);
        format!(
            "table inet purr_lease {{
 set ports {{ type inet_service; flags timeout; elements = {{ {allowed} }}; }}
 chain ingress {{ type filter hook input priority 0; policy drop;
  iifname \"lo\" accept
  iifname \"tenant0\" ip saddr {peer} ip daddr {local} tcp sport @ports ct state established accept
 }}
 chain egress {{ type filter hook output priority 0; policy drop;
  oifname \"lo\" accept
  oifname \"tenant0\" ip saddr {local} ip daddr {peer} tcp dport @ports accept
 }}
 chain transit {{ type filter hook forward priority 0; policy drop; }}
}}"
        )
    }

    fn connect_filter(&self) -> io::Result<()> {
        let path = std::env::var_os("PURR_TENANT_CGROUP")
            .map(PathBuf::from)
            .ok_or_else(|| bad("missing protected cgroup"))?;
        let inode = std::env::var("PURR_TENANT_CGROUP_INO")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| bad("missing cgroup identity"))?;
        let (job, attempt) = self.run;
        if !path.starts_with(crate::cgroup::MOUNT)
            || !(path.ends_with(format!("job_{job}"))
                || path.ends_with(format!("job_{job}.{attempt}")))
            || fs::canonicalize(&path)? != path
        {
            return Err(bad("wrong tenant cgroup"));
        }
        let group = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&path)?;
        let meta = group.metadata()?;
        let events = format!("/proc/self/fd/{}/cgroup.events", group.as_raw_fd());
        if meta.ino() != inode
            || meta.uid() != 0
            || !fs::read_to_string(events)?
                .lines()
                .any(|l| l == "populated 0")
        {
            return Err(bad("changed or occupied tenant cgroup"));
        }
        let ports: Vec<_> = self.ports.iter().copied().collect();
        purr_sys::bpf::tenant_gateway(group.as_fd(), self.host, &ports)
            .map_err(|e| io::Error::other(format!("tenant connection filter: {e}")))
    }

    fn apply(&self) -> io::Result<()> {
        let lock = self.lock()?;
        let gateway = File::open(Path::new("/run/netns").join(self.gateway))?;
        if same_namespace(&gateway, &File::open("/proc/self/ns/net")?)? {
            return Err(bad("a gateway cannot be the host namespace"));
        }
        let gate = Namespace {
            file: &gateway,
            lock: &lock,
        };
        let record = self.record();
        let saved = match fs::read_to_string(&record) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let name = self.name();
        let mark = format!("purr-{}", self.token);
        let active = format!(
            "active {} {} {} {} {}",
            self.token,
            self.gateway,
            gateway.metadata()?.ino(),
            self.host,
            self.job
        );
        let closed = format!("revoked {}", self.token);
        if self.action == "revoke" {
            if let Some(existing) = &saved {
                if existing == &closed {
                    return Ok(());
                }
                if existing.starts_with("revoked ") {
                    // A late withdrawal must not overwrite the newest tombstone.
                    let slot = self.runtime.join(format!("uid-{}", self.uid));
                    if fs::read_to_string(slot).as_deref().ok() != Some(self.token) {
                        return Ok(());
                    }
                } else if !existing.starts_with("active ") {
                    return Err(bad("unrecognized tenant network record"));
                }
                if existing.starts_with("active ") && existing != &active {
                    if existing.split_whitespace().nth(1) == Some(self.token) {
                        return Err(bad("gateway changed with live tenant attachments"));
                    }
                    // Revocation for an old generation cannot withdraw a new one.
                    return Ok(());
                }
            }
            if saved.as_ref() == Some(&active) {
                if let Some(alias) = gate.alias(&name)? {
                    if alias != mark {
                        return Err(bad("gateway link ownership mismatch"));
                    }
                    gate.ip(&["link", "del", "dev", &name])?;
                    if gate.alias(&name)?.is_some() {
                        return Err(bad("gateway link survived withdrawal"));
                    }
                }
                // A detached veth alone leaves accepted TCP sockets alive.
                // Do this also on retry after a crash between delete and close.
                gate.close_sessions(self.host, self.job)?;
            }
            return spool::write(&record, closed.as_bytes());
        }
        self.live()?;
        self.valid_until()?;
        if saved.as_ref() == Some(&closed)
            || saved.as_deref().is_some_and(|s| !s.starts_with("revoked "))
            || gate.alias(&name)?.is_some()
        {
            return Err(bad("gateway slot is busy, revoked or unreconciled"));
        }
        let target = File::open(self.namespace)?;
        if same_namespace(&target, &gateway)?
            || same_namespace(&target, &File::open("/proc/self/ns/net")?)?
        {
            return Err(bad("tenant network must be distinct from host and gateway"));
        }
        let tenant = Namespace {
            file: &target,
            lock: &lock,
        };
        let entries = tenant.links()?;
        if entries.len() != 1 || entries[0].get("ifname").and_then(Value::as_str) != Some("lo") {
            return Err(bad("expected an unused tenant network namespace"));
        }
        spool::write(&record, active.as_bytes())?;
        self.connect_filter()?;
        tenant.command(NFT, &[&self.rules(self.valid_until()?)])?;
        tenant.ip(&[
            "link",
            "add",
            "tenant0",
            "type",
            "veth",
            "peer",
            "name",
            &name,
            "netns",
            self.gateway,
        ])?;
        gate.ip(&["link", "set", "dev", &name, "alias", &mark])?;
        if gate.alias(&name)?.as_deref() != Some(&mark) {
            return Err(bad("gateway did not retain lease identity"));
        }
        gate.ip(&["addr", "add", &format!("{}/30", self.host), "dev", &name])?;
        tenant.ip(&["addr", "add", &format!("{}/30", self.job), "dev", "tenant0"])?;
        tenant.ip(&["link", "set", "lo", "up"])?;
        tenant.ip(&["link", "set", "tenant0", "up"])?;
        self.live()?;
        self.valid_until()?;
        gate.ip(&["link", "set", "dev", &name, "up"])?;
        Ok(())
    }
}

fn same_namespace(a: &File, b: &File) -> io::Result<bool> {
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

struct Namespace<'a> {
    file: &'a File,
    lock: &'a File,
}

impl Namespace<'_> {
    fn close_sessions(&self, host: Ipv4Addr, job: Ipv4Addr) -> io::Result<()> {
        let (host, job) = (host.to_string(), job.to_string());
        let sockets = |flags: &str| {
            self.command(
                SS,
                &[flags, "state", "connected", "src", &host, "dst", &job],
            )
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=errors propagated via ?; stdout of ss -KntH is unused
        let _ = sockets("-KntH")?;
        let remaining = sockets("-ntH")?;
        if String::from_utf8_lossy(&remaining).lines().any(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|state| state != "TIME-WAIT")
        }) {
            return Err(bad("the gateway still has an active tenant connection"));
        }
        Ok(())
    }

    fn command(&self, program: &str, args: &[&str]) -> io::Result<Vec<u8>> {
        let proc = format!(
            "--net=/proc/{}/fd/{}",
            std::process::id(),
            self.file.as_raw_fd()
        );
        let output = Command::new(ENTER)
            .arg(proc)
            .arg("--")
            .arg(program)
            .args(args)
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::from(self.lock.try_clone()?))
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "{program} refused operation: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(output.stdout)
    }

    fn ip(&self, args: &[&str]) -> io::Result<()> {
        self.command(IP, args).map(drop)
    }

    fn links(&self) -> io::Result<Vec<Value>> {
        let raw = self.command(IP, &["-j", "-d", "link", "show"])?;
        match parse(&raw).map_err(io::Error::other)? {
            Value::Array(links) => Ok(links),
            Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Object(_) => Err(bad("cannot inspect gateway links")),
        }
    }

    fn alias(&self, name: &str) -> io::Result<Option<String>> {
        Ok(self
            .links()?
            .into_iter()
            .find(|l| l.get("ifname").and_then(Value::as_str) == Some(name))
            .map(|l| {
                l.get("ifalias")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            }))
    }
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves daemon CLI Result<_, String> contract
/// Process an activation or withdrawal from a trusted tenant launcher.
///
/// # Errors
/// Returns an error if arguments are invalid, namespace/policy validation fails, or a
/// network/session command returns an error.
pub fn run(args: &[String]) -> Result<(), String> {
    let request = Request::decode(args).map_err(|e| e.to_string())?;
    request.apply().map_err(|e| e.to_string())?;
    println!("{{\"message\":\"{} {}\"}}", request.action, request.token);
    Ok(())
}
