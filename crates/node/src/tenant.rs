//! Attempt-specific, short-lived credentials and a fail-closed fabric lease.
//! The protected node spool contains recovery metadata only. Credential bytes
//! live on an administrator-selected tmpfs and never enter a job description.

mod identity;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::ids::Run;
use purr_core::plugin::Hook;
use purr_core::tenant::{Policy, live};
use purr_core::time::Time;
use purr_plugin::run;
use purr_sys::view::View;
use serde::{Deserialize, Serialize};

use crate::env::Env;
use crate::proto::Order;
use crate::spool;

pub(crate) const MARKER: &str = "tenant-managed";
const INTENT: &str = "tenant-intent-v1";
const STOP: &str = "tenant-revoked";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    run: Run,
    uid: u32,
    generation: u128,
    end: u64,
    uri: String,
    program: String,
    fabric: Option<String>,
    runtime: PathBuf,
    group: PathBuf,
}

impl Saved {
    fn files(&self) -> PathBuf {
        self.runtime.join(format!("lease-{:032x}", self.generation))
    }

    fn slot(&self) -> PathBuf {
        self.runtime.join(format!("uid-{}", self.uid))
    }

    fn owned(&self) -> io::Result<bool> {
        match fs::read_to_string(self.slot()) {
            Ok(text) => Ok(text == format!("{:032x}", self.generation)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The program publishes and withdraws a live identity. It is responsible
    /// for any configured network/PKey operations, under the same generation.
    fn policy(&self, namespace: Option<&Path>) -> io::Result<()> {
        purr_plugin::trust::check(Path::new(&self.program), &[], &[]).map_err(io::Error::other)?;
        let action = if namespace.is_some() {
            "activate"
        } else {
            "revoke"
        };
        let token = format!("{:032x}", self.generation);
        let command = vec![
            self.program.clone(),
            action.into(),
            token.clone(),
            self.uri.clone(),
            self.uid.to_string(),
            self.end.to_string(),
            self.fabric.clone().unwrap_or_else(|| "-".into()),
            namespace.map_or_else(|| "-".into(), |p| p.display().to_string()),
            self.files().join("svid.pem").display().to_string(),
        ];
        let mut env = vec![("PATH".into(), "/usr/bin:/bin".into())];
        // Keep the original directory pinned for the whole activation.
        // Revoke must still work after the cgroup has gone away.
        let group = namespace.map(|_| File::open(&self.group)).transpose()?;
        if let Some(group) = &group {
            env.push((
                "PURR_TENANT_CGROUP".into(),
                self.group.as_os_str().to_owned(),
            ));
            env.push((
                "PURR_TENANT_CGROUP_INO".into(),
                group.metadata()?.ino().to_string().into(),
            ));
        }
        let launch = run::Launch {
            command: &command,
            env: Some(&env),
            dir: Some(Path::new("/")),
            group: true,
        };
        let approved = run::once(&launch, "{}", Hook::JobEnd, 4096, Duration::from_secs(5))
            .is_ok_and(|a| a.refuse.is_none() && a.message == Some(format!("{action} {token}")));
        if approved {
            Ok(())
        } else {
            Err(io::Error::other(
                "tenant policy did not acknowledge the current generation",
            ))
        }
    }

    fn revoke(&self) -> io::Result<()> {
        let key = self.files().join("key.pem");
        let removed = match fs::remove_file(key) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
        self.policy(None)?;
        removed
    }

    fn cleanup(&self, dir: &Path, slot: &File) -> io::Result<()> {
        if saved(dir)?.as_ref() != Some(self) {
            return Err(io::Error::other("tenant generation changed"));
        }
        match fs::remove_dir_all(self.files()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        if self.owned()? {
            slot.set_len(0)?;
        }
        fs::remove_file(dir.join(INTENT))?;
        File::open(dir)?.sync_all()
    }
}

fn saved(dir: &Path) -> io::Result<Option<Saved>> {
    let path = dir.join(INTENT);
    if !path.try_exists()? {
        return Ok(None);
    }
    let parent = fs::symlink_metadata(dir)?;
    if !parent.is_dir() || parent.uid() != 0 || parent.mode() & 0o022 != 0 {
        return Err(io::Error::other("untrusted tenant spool"));
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("untrusted tenant intent"));
    }
    let intent = spool::load(&path).ok_or_else(|| io::Error::other("damaged tenant intent"))?;
    Ok(Some(intent))
}

fn reservation(runtime: &Path, uid: u32) -> io::Result<File> {
    let path = runtime.join(format!("uid-{uid}"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

fn reserve(p: &Policy) -> io::Result<(u32, File)> {
    for uid in p.first..p.first + p.count {
        if purr_sys::user::by_uid(uid).is_some() || purr_sys::user::group_name(uid).is_some() {
            continue;
        }
        if let Ok(file) = reservation(Path::new(&p.runtime), uid)
            && file.metadata()?.len() == 0
        {
            return Ok((uid, file));
        }
    }
    Err(io::Error::other("no unused tenant uid/gid is available"))
}

pub(crate) struct Lease {
    intent: Saved,
    dir: PathBuf,
    slot: File,
    revoked: bool,
    until: Instant,
    pub(crate) next: Instant,
}

impl Lease {
    pub(crate) fn begin(
        dir: &Path,
        order: &Order,
        policy: &Policy,
        group: &Path,
        now: Time,
    ) -> io::Result<(Self, View)> {
        identity::trusted(policy)?;
        let spool = dir
            .parent()
            .ok_or_else(|| io::Error::other("missing tenant spool"))?;
        let meta = fs::metadata(spool)?;
        if meta.uid() != 0 || meta.mode() & 0o022 != 0 || saved(spool)?.is_some() {
            return Err(io::Error::other("busy or insecure tenant spool"));
        }
        let info = &order.launch.info;
        let run = info.run;
        let (uid, mut slot) = reserve(policy)?;
        let mut bytes = [0; 16];
        if rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty())?
            != bytes.len()
        {
            return Err(io::Error::other("short random workload id"));
        }
        let generation = u128::from_le_bytes(bytes);
        let uri = format!(
            "spiffe://{}/purr/{}/job/{}/attempt/{}/node/{}/{generation:032x}",
            policy.domain, policy.name, run.job, run.attempt, order.launch.rank
        );
        let seconds = u64::try_from(now.secs()).map_err(io::Error::other)?;
        let end = seconds
            .saturating_add(u64::from(policy.seconds))
            .min((info.started + info.limit).secs().max(0) as u64);
        if end <= seconds {
            return Err(io::Error::other("tenant allocation already expired"));
        }
        let intent = Saved {
            run,
            uid,
            generation,
            uri,
            end,
            runtime: policy.runtime.clone().into(),
            group: group.to_owned(),
            program: policy.program.clone(),
            fabric: policy.fabric.clone(),
        };
        let path = spool.join(INTENT);
        spool::write(
            &path,
            &postcard::to_stdvec(&intent).map_err(io::Error::other)?,
        )?;
        File::open(path)?.sync_all()?;
        File::open(spool)?.sync_all()?;
        write!(slot, "{generation:032x}")?;
        let mut lease = Self {
            intent,
            dir: spool.to_owned(),
            slot,
            revoked: false,
            until: Instant::now() + Duration::from_secs(end - seconds),
            next: Instant::now(),
        };
        match lease.activate(dir, order, policy) {
            Ok(view) => Ok((lease, view)),
            Err(e) => {
                lease.release()?;
                Err(e)
            }
        }
    }

    fn activate(&mut self, dir: &Path, order: &Order, policy: &Policy) -> io::Result<View> {
        identity::issue(policy, &self.intent, order.launch.script.as_deref())?;
        let target = dir.join("tenant-root");
        spool::make_dir(&target, 0o700)?;
        let alloc = &order.launch.info.alloc.nodes[order.launch.rank as usize];
        let bytes = alloc.mem_mb.max(1).saturating_mul(1 << 20);
        let view = purr_sys::view::make_tenant(
            Path::new(&policy.root),
            &target,
            &self.intent.files(),
            self.intent.uid,
            bytes,
        )
        .map_err(|(_, e)| io::Error::other(format!("cannot create isolated tenant view: {e}")))?;
        let net = view
            .network_path()
            .ok_or_else(|| io::Error::other("missing tenant network"))?;
        self.check(crate::shepherd::now())?;
        self.intent.policy(Some(&net))?;
        self.check(crate::shepherd::now())?;
        Ok(view)
    }

    pub(crate) fn check(&mut self, now: Time) -> io::Result<()> {
        let marker = self.dir.join(spool::run_name(self.intent.run)).join(STOP);
        let now = u64::try_from(now.secs()).map_err(io::Error::other)?;
        let token = fs::read_to_string(self.intent.slot())?;
        let token = u128::from_str_radix(&token, 16).map_err(io::Error::other)?;
        if !live(
            self.intent.generation,
            token,
            now,
            self.intent.end,
            self.revoked || marker.try_exists()? || Instant::now() >= self.until,
        ) {
            return Err(io::Error::other("tenant lease expired or was revoked"));
        }
        self.next = (Instant::now() + Duration::from_secs(1)).min(self.until);
        Ok(())
    }

    pub(crate) fn environment(&self, env: &mut Env) {
        for name in ["SLURM_JWT", "SSH_AUTH_SOCK", "PURR_RUN_DIR", "PURR_OUTCOME"] {
            env.unset(name);
        }
        env.set("HOME", "/work");
        env.set("TMPDIR", "/tmp");
        env.set("PATH", "/usr/local/bin:/usr/bin:/bin");
        env.set("PURR_TENANT_UID", self.intent.uid.to_string());
        env.set("PURR_SPIFFE_ID", &self.intent.uri);
        env.set("PURR_SVID_CERT", "/run/svid.pem");
        env.set("PURR_SVID_KEY", "/run/key.pem");
        env.set("PURR_SVID_BUNDLE", "/run/bundle.pem");
    }

    pub(crate) fn revoke(&mut self) -> io::Result<()> {
        if !self.revoked {
            self.intent.revoke()?;
            self.revoked = true;
        }
        Ok(())
    }

    pub(crate) fn release(mut self) -> io::Result<()> {
        self.revoke()?;
        self.intent.cleanup(&self.dir, &self.slot)
    }
}

pub(crate) fn pending(dir: &Path) -> io::Result<Option<Run>> {
    Ok(saved(dir)?.map(|s| s.run))
}

/// When a daemon takes over, withdraw a previous tenant lease even if its
/// job supervisor is still alive. The supervisor owns final UID release.
pub(crate) fn interrupt(dir: &Path, run: Run) -> io::Result<()> {
    let job = dir.join(spool::run_name(run));
    if job.try_exists()? {
        spool::write(&job.join(STOP), b"revoked")?;
    }
    if let Some(s) = saved(dir)?.filter(|s| s.run == run) {
        s.revoke()?;
    }
    Ok(())
}

/// Recovery never releases the numeric identity while any process survives.
pub(crate) fn recover(dir: &Path, run: Run) -> io::Result<()> {
    let Some(intent) = saved(dir)? else {
        return Ok(());
    };
    if intent.run != run {
        return Err(io::Error::other("another run owns the tenant lease"));
    }
    intent.revoke()?;
    let slot = reservation(&intent.runtime, intent.uid)?;
    if intent.group.try_exists()? {
        let events = fs::read_to_string(intent.group.join("cgroup.events"))?;
        if !events.lines().any(|l| l == "populated 0") {
            return Err(io::Error::other("tenant processes still alive"));
        }
    }
    intent.cleanup(dir, &slot)
}
