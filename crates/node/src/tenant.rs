//! Attempt-specific, short-lived credentials and a fail-closed fabric lease.
//! The protected node spool contains recovery metadata only. Credential bytes
//! live on an administrator-selected tmpfs and never enter a job description.

mod identity;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{Ordering, fence};
use std::time::{Duration, Instant};

use purr_core::ids::Run;
use purr_core::tenant::{
    FabricKind, FabricOp, FabricRequest, PKeyMembership, PKeyValue, Policy, live,
};
use purr_core::time::Time;
use purr_sys::view::View;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::env::Env;
use crate::proto::Order;
use crate::spool;
use crate::tenant_fabric::{
    CredentialRevoker, FabricError, FabricProvider, RevocationState, SubprocessCredentialRevoker,
    SubprocessFabricProvider,
};

pub(crate) const MARKER: &str = "tenant-managed";
const INTENT: &str = "tenant-intent-v1";
const INTENT_MAGIC: &[u8; 8] = b"PRTI01\0\0";
const MAX_INTENT_BYTES: u64 = 64 * 1024;
const MAX_WIPE_BYTES: u64 = 64 * 1024 * 1024;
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

fn zeroize_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
    fence(Ordering::SeqCst);
}

fn wipe_and_remove(path: &Path) -> io::Result<()> {
    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // Unprivileged callers (e.g., unit tests on mode 0400 files) may own the
            // file without write permission; root has CAP_DAC_OVERRIDE in production.
            let pre = fs::symlink_metadata(path)?;
            if !pre.is_file()
                || pre.uid() != rustix::process::geteuid().as_raw()
                || pre.nlink() != 1
            {
                return Err(e);
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            let reopened = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let post = reopened.metadata()?;
            if (post.dev(), post.ino()) != (pre.dev(), pre.ino()) {
                return Err(io::Error::other("tenant secret file replaced during wipe"));
            }
            reopened
        }
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other(
            "refusing to wipe non-regular or hardlinked tenant file",
        ));
    }
    let mut remaining = meta.len().min(MAX_WIPE_BYTES);
    let mut zeros = [0_u8; 4096];
    zeroize_bytes(&mut zeros);
    while remaining > 0 {
        let take = remaining.min(zeros.len() as u64) as usize;
        file.write_all(&zeros[..take])?;
        remaining -= take as u64;
    }
    zeroize_bytes(&mut zeros);
    file.sync_data()?;
    file.set_len(0)?;
    file.sync_data()?;
    drop(file);
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn open_slot_checked(path: &Path, expected_owner: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != expected_owner
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > 128
    {
        return Err(io::Error::other("untrusted tenant uid reservation file"));
    }
    Ok(file)
}

fn read_slot_text(path: &Path, expected_owner: u32) -> io::Result<String> {
    let file = open_slot_checked(path, expected_owner)?;
    let mut buf = Vec::new();
    file.take(129).read_to_end(&mut buf)?;
    if buf.len() > 128 {
        return Err(io::Error::other(
            "tenant uid reservation file grew too large",
        ));
    }
    String::from_utf8(buf).map_err(io::Error::other)
}

fn write_intent_for_uid(dir: &Path, intent: &Saved, expected_owner: u32) -> io::Result<()> {
    let path = dir.join(INTENT);
    let partial = path.with_extension("tmp");
    let payload = postcard::to_stdvec(intent).map_err(io::Error::other)?;
    let digest = Sha256::digest(&payload);
    let total = INTENT_MAGIC
        .len()
        .saturating_add(digest.len())
        .saturating_add(payload.len());
    if total as u64 > MAX_INTENT_BYTES {
        return Err(io::Error::other("tenant intent exceeds maximum size"));
    }
    let mut encoded = Vec::with_capacity(total.min(MAX_INTENT_BYTES as usize));
    encoded.extend_from_slice(INTENT_MAGIC);
    encoded.extend_from_slice(&digest);
    encoded.extend_from_slice(&payload);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&partial)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != expected_owner
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(io::Error::other("untrusted tenant intent temporary file"));
    }
    let written = (|| -> io::Result<()> {
        file.write_all(&encoded)?;
        file.sync_all()
    })();
    if let Err(err) = written {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort removal of incomplete temp intent file before returning error
        let _ = fs::remove_file(&partial);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&partial, &path) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort removal of temp intent file after failed rename
        let _ = fs::remove_file(&partial);
        return Err(err);
    }
    File::open(dir)?.sync_all()
}

fn write_slot_atomic(
    runtime: &Path,
    uid: u32,
    old_slot: &mut File,
    expected_owner: u32,
    contents: &[u8],
) -> io::Result<()> {
    let slot_path = runtime.join(format!("uid-{uid}"));
    let tmp_path = runtime.join(format!("uid-{uid}.tmp"));
    let mut tmp = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&tmp_path)?;
    let meta = tmp.metadata()?;
    if !meta.is_file()
        || meta.uid() != expected_owner
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of untrusted temp slot file before returning error
        let _ = fs::remove_file(&tmp_path);
        return Err(io::Error::other("untrusted tenant slot temporary file"));
    }
    // Lock the replacement inode before renaming it into place so a concurrent
    // reserve() can never acquire the new inode unlocked. Keep `old_slot` locked
    // until after rename and parent directory fsync complete.
    tmp.try_lock().map_err(io::Error::other)?;
    let written = (|| -> io::Result<()> {
        tmp.write_all(contents)?;
        tmp.sync_all()
    })();
    if let Err(err) = written {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of incomplete temp slot file before returning write error
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &slot_path) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of temp slot file after rename error
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    File::open(runtime)?.sync_all()?;
    *old_slot = tmp;
    Ok(())
}

fn activate_or_rollback<T>(
    activate: io::Result<T>,
    rollback: impl FnOnce() -> io::Result<()>,
) -> io::Result<T> {
    match activate {
        Ok(value) => Ok(value),
        Err(activate_err) => match rollback() {
            Ok(()) => Err(activate_err),
            Err(rollback_err) => Err(io::Error::new(
                activate_err.kind(),
                format!("{activate_err}; rollback failed: {rollback_err}"),
            )),
        },
    }
}

impl Saved {
    fn files(&self) -> PathBuf {
        self.runtime.join(format!("lease-{:032x}", self.generation))
    }

    fn slot(&self) -> PathBuf {
        self.runtime.join(format!("uid-{}", self.uid))
    }

    fn owned_for_uid(&self, expected_owner: u32) -> io::Result<bool> {
        match read_slot_text(&self.slot(), expected_owner) {
            Ok(text) => Ok(text == format!("{:032x}", self.generation)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn fabric_request(&self, namespace: Option<&Path>) -> FabricRequest {
        let op = if namespace.is_some() {
            FabricOp::Activate
        } else {
            FabricOp::Revoke
        };
        let kind = self.fabric.as_deref().and_then(|f| {
            if (f.starts_with("0x") || f.starts_with("0X"))
                && let Ok(pkey) = PKeyValue::parse(f)
            {
                Some(FabricKind::InfiniBandPKey {
                    pkey,
                    membership: PKeyMembership::Full,
                })
            } else if purr_core::tenant::name(f) {
                Some(FabricKind::LocalGateway {
                    gateway: f.to_owned(),
                })
            } else {
                None
            }
        });
        FabricRequest {
            op,
            generation: self.generation,
            uri: self.uri.clone(),
            uid: self.uid,
            end: self.end,
            fabric: self.fabric.clone(),
            kind,
            namespace: namespace.map(|p| p.display().to_string()),
            cert_path: self.files().join("svid.pem").display().to_string(),
        }
    }

    fn default_provider(&self, cgroup: Option<&Path>) -> SubprocessFabricProvider {
        SubprocessFabricProvider::new(PathBuf::from(&self.program), cgroup.map(Path::to_owned))
    }

    /// The provider publishes and withdraws a live identity. It is responsible
    /// for any configured network/PKey operations under the same generation.
    fn policy_with(
        &self,
        namespace: Option<&Path>,
        provider: &dyn FabricProvider,
    ) -> io::Result<()> {
        let req = self.fabric_request(namespace);
        let reply = match req.op {
            FabricOp::Activate => provider.activate(&req),
            FabricOp::Revoke => provider.revoke(&req),
        }
        .map_err(io::Error::from)?;
        if reply.is_ok_for(req.op, self.generation) {
            Ok(())
        } else {
            Err(io::Error::from(FabricError::ProtocolMismatch(format!(
                "provider reply {reply:?} does not satisfy {} {:032x}",
                req.op.as_str(),
                self.generation
            ))))
        }
    }

    fn revoke_with(&self, provider: &dyn FabricProvider) -> io::Result<()> {
        let key = self.files().join("key.pem");
        let removed = wipe_and_remove(&key);
        let policy_res = self.policy_with(None, provider);
        match (removed, policy_res) {
            (Ok(()), Ok(())) => Ok(()),
            (Ok(()), Err(e)) | (Err(e), Ok(())) => Err(e),
            (Err(key_err), Err(policy_err)) => Err(io::Error::new(
                policy_err.kind(),
                format!("{policy_err}; key wipe failed: {key_err}"),
            )),
        }
    }

    fn revoke(&self) -> io::Result<()> {
        let provider = self.default_provider(None);
        self.revoke_with(&provider)
    }

    fn cleanup_for_uid(&self, dir: &Path, slot: &File, expected_owner: u32) -> io::Result<()> {
        if saved_for_uid(dir, expected_owner)?.as_ref() != Some(self) {
            return Err(io::Error::other("tenant generation changed"));
        }
        let files = self.files();
        match fs::symlink_metadata(&files) {
            Ok(meta) if !meta.is_dir() => {
                return Err(io::Error::other(
                    "tenant lease directory is not a directory",
                ));
            }
            Ok(_) => {
                for name in ["key.pem", "svid.pem", "batch"] {
                    wipe_and_remove(&files.join(name))?;
                }
                fs::remove_dir_all(&files)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if self.owned_for_uid(expected_owner)? {
            slot.set_len(0)?;
            slot.sync_all()?;
        }
        fs::remove_file(dir.join(INTENT))?;
        File::open(dir)?.sync_all()
    }

    fn cleanup(&self, dir: &Path, slot: &File) -> io::Result<()> {
        self.cleanup_for_uid(dir, slot, 0)
    }
}

fn saved_for_uid(dir: &Path, expected_owner: u32) -> io::Result<Option<Saved>> {
    let parent_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(dir)?;
    let path = dir.join(INTENT);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let parent = parent_fd.metadata()?;
    if !parent.is_dir() || parent.uid() != expected_owner || parent.mode() & 0o022 != 0 {
        return Err(io::Error::other("untrusted tenant spool"));
    }
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != expected_owner
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_INTENT_BYTES
    {
        return Err(io::Error::other("untrusted tenant intent"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_INTENT_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INTENT_BYTES {
        return Err(io::Error::other("tenant intent exceeded maximum size"));
    }
    let payload = if let Some(rest) = bytes.strip_prefix(INTENT_MAGIC) {
        let (digest, payload) = rest
            .split_at_checked(32)
            .ok_or_else(|| io::Error::other("truncated tenant intent checksum"))?;
        if Sha256::digest(payload).as_slice() != digest {
            return Err(io::Error::other("tenant intent checksum mismatch"));
        }
        payload
    } else {
        // Backward compatibility with legacy unchecksummed `tenant-intent-v1`.
        &bytes
    };
    let (intent, trailing) = postcard::take_from_bytes::<Saved>(payload)
        .map_err(|_| io::Error::other("damaged tenant intent"))?;
    if !trailing.is_empty() {
        return Err(io::Error::other("trailing bytes in tenant intent"));
    }
    Ok(Some(intent))
}

fn saved(dir: &Path) -> io::Result<Option<Saved>> {
    saved_for_uid(dir, 0)
}

fn reservation_for_uid(runtime: &Path, uid: u32, expected_owner: u32) -> io::Result<File> {
    let path = runtime.join(format!("uid-{uid}"));
    for _ in 0..4 {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != expected_owner
            || meta.mode() & 0o077 != 0
            || meta.nlink() != 1
        {
            return Err(io::Error::other("untrusted tenant uid reservation file"));
        }
        file.try_lock().map_err(io::Error::other)?;
        // Verify the locked inode is still the one linked at `uid-{uid}` in case
        // an atomic slot replacement raced between open() and try_lock().
        if let Ok(live) = fs::symlink_metadata(&path)
            && live.ino() == meta.ino()
            && live.dev() == meta.dev()
        {
            return Ok(file);
        }
    }
    Err(io::Error::other(
        "tenant uid reservation changed concurrently",
    ))
}

fn reservation(runtime: &Path, uid: u32) -> io::Result<File> {
    reservation_for_uid(runtime, uid, 0)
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

fn build_revoker(policy: &Policy) -> io::Result<Option<(Arc<dyn CredentialRevoker>, bool)>> {
    let Some(cfg) = &policy.withdrawal else {
        return Ok(None);
    };
    if !cfg.valid() {
        return Err(io::Error::other(
            "invalid tenant credential revoker configuration",
        ));
    }
    purr_plugin::trust::check(Path::new(&cfg.program), &[], &[]).map_err(io::Error::other)?;
    Ok(Some((
        Arc::new(SubprocessCredentialRevoker::from_config(cfg)),
        cfg.fail_closed,
    )))
}

fn log_revoker_error(message: &str) {
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stderr warning if shepherd stderr pipe is closed
    let _ = writeln!(io::stderr(), "purr shepherd: {message}");
}

pub(crate) struct Lease {
    intent: Saved,
    dir: PathBuf,
    slot: File,
    revoked: bool,
    until: Instant,
    pub(crate) next: Instant,
    provider: Arc<dyn FabricProvider>,
    revoker: Option<Arc<dyn CredentialRevoker>>,
    revoker_fail_closed: bool,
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
        let revoker_cfg = build_revoker(policy)?;
        let spool = dir
            .parent()
            .ok_or_else(|| io::Error::other("missing tenant spool"))?;
        let meta = fs::symlink_metadata(spool)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 || saved(spool)?.is_some()
        {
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
        write_intent_for_uid(spool, &intent, 0)?;
        let token = format!("{generation:032x}");
        write_slot_atomic(
            Path::new(&policy.runtime),
            uid,
            &mut slot,
            0,
            token.as_bytes(),
        )?;
        let provider: Arc<dyn FabricProvider> = Arc::new(intent.default_provider(Some(group)));
        let mut lease = Self {
            intent,
            dir: spool.to_owned(),
            slot,
            revoked: false,
            until: Instant::now() + Duration::from_secs(end - seconds),
            next: Instant::now(),
            provider,
            revoker: None,
            revoker_fail_closed: true,
        };
        if let Some((revoker, fail_closed)) = revoker_cfg {
            lease = lease.with_revoker(revoker, fail_closed);
        }
        match lease.activate(dir, order, policy) {
            Ok(view) => Ok((lease, view)),
            Err(err) => activate_or_rollback(Err(err), || lease.release()),
        }
    }

    pub(crate) fn with_revoker(
        mut self,
        revoker: Arc<dyn CredentialRevoker>,
        fail_closed: bool,
    ) -> Self {
        self.revoker = Some(revoker);
        self.revoker_fail_closed = fail_closed;
        self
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
        let provider = Arc::clone(&self.provider);
        self.intent.policy_with(Some(&net), provider.as_ref())?;
        self.check(crate::shepherd::now())?;
        Ok(view)
    }

    fn check_for_uid(&mut self, now: Time, expected_owner: u32) -> io::Result<()> {
        let marker = self.dir.join(spool::run_name(self.intent.run)).join(STOP);
        let now = u64::try_from(now.secs()).map_err(io::Error::other)?;
        let token = read_slot_text(&self.intent.slot(), expected_owner)?;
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
        if let Some(revoker) = &self.revoker {
            // Do not set `self.revoked = true` here so the subsequent Lease::revoke()
            // still wipes `key.pem` and notifies the fabric provider.
            match revoker.poll(self.intent.generation, &self.intent.uri, self.intent.uid) {
                Ok(RevocationState::Active) => {}
                Ok(RevocationState::Revoked { reason }) => {
                    return Err(io::Error::other(format!(
                        "tenant lease revoked externally: {reason}"
                    )));
                }
                // Tampered or untrusted revoker executables always fail closed.
                Err(e @ FabricError::Untrusted(_)) => {
                    return Err(io::Error::other(format!(
                        "tenant revocation check failed: {e}"
                    )));
                }
                Err(e) if self.revoker_fail_closed => {
                    return Err(io::Error::other(format!(
                        "tenant revocation check failed: {e}"
                    )));
                }
                Err(e) => {
                    log_revoker_error(&format!(
                        "tenant revocation check error ignored (fail_closed=false) for generation {:032x}: {e}",
                        self.intent.generation
                    ));
                }
            }
        }
        self.next = (Instant::now() + Duration::from_secs(1)).min(self.until);
        Ok(())
    }

    pub(crate) fn check(&mut self, now: Time) -> io::Result<()> {
        self.check_for_uid(now, 0)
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
            let local_res = self.intent.revoke_with(self.provider.as_ref());
            let ext_res = match &self.revoker {
                Some(revoker) => revoker
                    .withdraw(self.intent.generation, &self.intent.uri, self.intent.uid)
                    .map_err(io::Error::from),
                None => Ok(()),
            };
            match (local_res, ext_res) {
                (Ok(()), Ok(())) => {
                    self.revoked = true;
                }
                (Ok(()), Err(e)) | (Err(e), Ok(())) => return Err(e),
                (Err(local_err), Err(ext_err)) => {
                    return Err(io::Error::new(
                        local_err.kind(),
                        format!("{local_err}; external revocation failed: {ext_err}"),
                    ));
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::ids::JobId;
    use purr_core::tenant::FabricReply;
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn sample_saved(runtime: &Path, generation: u128) -> Saved {
        Saved {
            run: Run {
                job: JobId(7),
                attempt: 1,
            },
            uid: 210_000,
            generation,
            end: 9_999_999_999,
            uri: format!("spiffe://lab.example/purr/lab/job/7/attempt/1/node/0/{generation:032x}"),
            program: "/bin/false".into(),
            fabric: Some("alpha".into()),
            runtime: runtime.to_owned(),
            group: PathBuf::from("/sys/fs/cgroup/job_7.1"),
        }
    }

    struct MockProvider {
        activate_res: Mutex<Option<Result<FabricReply, FabricError>>>,
        revoke_res: Mutex<Option<Result<FabricReply, FabricError>>>,
        revoked: Mutex<Vec<u128>>,
    }

    impl FabricProvider for MockProvider {
        fn activate(&self, req: &FabricRequest) -> Result<FabricReply, FabricError> {
            self.activate_res
                .lock()
                .map_err(|_| FabricError::InvalidState("poisoned".into()))?
                .take()
                .unwrap_or(Ok(FabricReply::Applied {
                    generation: req.generation,
                }))
        }

        fn revoke(&self, req: &FabricRequest) -> Result<FabricReply, FabricError> {
            self.revoked
                .lock()
                .map_err(|_| FabricError::InvalidState("poisoned".into()))?
                .push(req.generation);
            self.revoke_res
                .lock()
                .map_err(|_| FabricError::InvalidState("poisoned".into()))?
                .take()
                .unwrap_or(Ok(FabricReply::Revoked {
                    generation: req.generation,
                }))
        }
    }

    struct MockRevoker {
        poll_res: Mutex<Result<RevocationState, FabricError>>,
        withdrawn: Mutex<Vec<u128>>,
    }

    impl CredentialRevoker for MockRevoker {
        fn poll(
            &self,
            _generation: u128,
            _uri: &str,
            _uid: u32,
        ) -> Result<RevocationState, FabricError> {
            self.poll_res
                .lock()
                .map_err(|_| FabricError::InvalidState("poisoned".into()))?
                .clone()
        }

        fn withdraw(&self, generation: u128, _uri: &str, _uid: u32) -> Result<(), FabricError> {
            self.withdrawn
                .lock()
                .map_err(|_| FabricError::InvalidState("poisoned".into()))?
                .push(generation);
            Ok(())
        }
    }

    #[test]
    fn saved_accepts_checksummed_and_legacy_intents() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let runtime = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let intent = sample_saved(runtime.path(), 0x00ab_cdef);

        write_intent_for_uid(dir.path(), &intent, me())?;
        assert_eq!(saved_for_uid(dir.path(), me())?, Some(intent.clone()));

        let raw = postcard::to_stdvec(&intent)?;
        let path = dir.path().join(INTENT);
        fs::write(&path, &raw)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert_eq!(saved_for_uid(dir.path(), me())?, Some(intent));
        Ok(())
    }

    #[test]
    fn saved_rejects_symlink_bad_mode_corrupt_checksum_and_trailing_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let runtime = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let intent = sample_saved(runtime.path(), 0x1234);
        let path = dir.path().join(INTENT);

        // Corrupt checksum byte.
        write_intent_for_uid(dir.path(), &intent, me())?;
        let mut data = fs::read(&path)?;
        data[10] ^= 0xff;
        fs::write(&path, &data)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(saved_for_uid(dir.path(), me()).is_err());

        // Trailing bytes on legacy format.
        let mut legacy = postcard::to_stdvec(&intent)?;
        legacy.push(0x42);
        fs::write(&path, &legacy)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(saved_for_uid(dir.path(), me()).is_err());

        // Loose permissions.
        write_intent_for_uid(dir.path(), &intent, me())?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(saved_for_uid(dir.path(), me()).is_err());

        // Symlink.
        let target = dir.path().join("other");
        fs::rename(&path, &target)?;
        symlink(&target, &path)?;
        assert!(saved_for_uid(dir.path(), me()).is_err());
        Ok(())
    }

    #[test]
    fn reservation_rejects_symlink_bad_mode_and_hardlink() -> Result<(), Box<dyn std::error::Error>>
    {
        let runtime = tempfile::tempdir()?;
        let slot = runtime.path().join("uid-210000");

        // Loose mode rejected.
        fs::write(&slot, b"")?;
        fs::set_permissions(&slot, fs::Permissions::from_mode(0o644))?;
        assert!(reservation_for_uid(runtime.path(), 210_000, me()).is_err());

        // Hardlink rejected.
        fs::set_permissions(&slot, fs::Permissions::from_mode(0o600))?;
        let hard = runtime.path().join("hardlink");
        fs::hard_link(&slot, &hard)?;
        assert!(reservation_for_uid(runtime.path(), 210_000, me()).is_err());
        fs::remove_file(&hard)?;

        // Symlink rejected.
        fs::remove_file(&slot)?;
        let target = runtime.path().join("target");
        fs::write(&target, b"")?;
        symlink(&target, &slot)?;
        assert!(reservation_for_uid(runtime.path(), 210_000, me()).is_err());
        Ok(())
    }

    #[test]
    fn slot_write_is_atomic_and_preserves_exclusive_lock() -> Result<(), Box<dyn std::error::Error>>
    {
        let runtime = tempfile::tempdir()?;
        let mut slot = reservation_for_uid(runtime.path(), 210_000, me())?;
        let token = format!("{:032x}", 0xfeed_u128);
        write_slot_atomic(runtime.path(), 210_000, &mut slot, me(), token.as_bytes())?;
        assert_eq!(
            read_slot_text(&runtime.path().join("uid-210000"), me())?,
            token
        );
        assert!(!runtime.path().join("uid-210000.tmp").exists());
        // The replacement inode must remain exclusively locked.
        assert!(reservation_for_uid(runtime.path(), 210_000, me()).is_err());
        Ok(())
    }

    #[test]
    fn lease_begin_preserves_activation_error_when_rollback_fails() {
        let err =
            activate_or_rollback::<()>(Err(io::Error::other("primary activation error")), || {
                Err(io::Error::other("rollback revoke error"))
            });
        let msg = err.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(msg.contains("primary activation error"), "{msg}");
        assert!(
            msg.contains("rollback failed: rollback revoke error"),
            "{msg}"
        );

        let clean =
            activate_or_rollback::<()>(Err(io::Error::other("only activation error")), || Ok(()));
        assert_eq!(
            clean.err().map(|e| e.to_string()).as_deref(),
            Some("only activation error")
        );
    }

    #[test]
    fn wipe_and_remove_zeroes_and_truncates_secrets_before_unlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let runtime = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let intent = sample_saved(runtime.path(), 0x5555);
        write_intent_for_uid(dir.path(), &intent, me())?;
        let mut slot = reservation_for_uid(runtime.path(), intent.uid, me())?;
        let tok = format!("{:032x}", intent.generation);
        write_slot_atomic(runtime.path(), intent.uid, &mut slot, me(), tok.as_bytes())?;

        let files = intent.files();
        fs::create_dir(&files)?;
        for name in ["key.pem", "svid.pem", "batch"] {
            let p = files.join(name);
            fs::write(&p, b"SENSITIVE-SECRET-BYTES")?;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o400))?;
        }
        // Directly wipe one file first, then let cleanup wipe the rest.
        wipe_and_remove(&files.join("key.pem"))?;
        assert!(!files.join("key.pem").exists());
        intent.cleanup_for_uid(dir.path(), &slot, me())?;
        assert!(!files.exists());
        assert_eq!(slot.metadata()?.len(), 0);
        assert!(!dir.path().join(INTENT).exists());

        let mut buf = [0xaa_u8; 16];
        zeroize_bytes(&mut buf);
        assert_eq!(buf, [0_u8; 16]);
        Ok(())
    }

    #[test]
    fn mock_provider_partial_activation_and_revoker_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let runtime = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let intent = sample_saved(runtime.path(), 0x7777);
        write_intent_for_uid(dir.path(), &intent, me())?;
        let mut slot = reservation_for_uid(runtime.path(), intent.uid, me())?;
        let tok = format!("{:032x}", intent.generation);
        write_slot_atomic(runtime.path(), intent.uid, &mut slot, me(), tok.as_bytes())?;

        let provider = Arc::new(MockProvider {
            activate_res: Mutex::new(Some(Err(FabricError::PartialActivation(
                "failed after veth add".into(),
            )))),
            revoke_res: Mutex::new(Some(Ok(FabricReply::Revoked {
                generation: intent.generation,
            }))),
            revoked: Mutex::new(Vec::new()),
        });
        let err = intent.policy_with(Some(Path::new("/proc/1/ns/net")), provider.as_ref());
        assert!(
            err.err()
                .is_some_and(|e| e.to_string().contains("partial fabric activation"))
        );

        let revoker = Arc::new(MockRevoker {
            poll_res: Mutex::new(Ok(RevocationState::Revoked {
                reason: "operator withdrew".into(),
            })),
            withdrawn: Mutex::new(Vec::new()),
        });
        let mut lease = Lease {
            intent: intent.clone(),
            dir: dir.path().to_owned(),
            slot,
            revoked: false,
            until: Instant::now() + Duration::from_secs(60),
            next: Instant::now(),
            provider: Arc::clone(&provider) as Arc<dyn FabricProvider>,
            revoker: Some(Arc::clone(&revoker) as Arc<dyn CredentialRevoker>),
            revoker_fail_closed: true,
        };

        let check_err = lease.check_for_uid(Time::from_secs(1), me());
        assert!(
            check_err
                .err()
                .is_some_and(|e| e.to_string().contains("operator withdrew"))
        );
        // Must remain unrevoked locally so lease.revoke() actually executes.
        assert!(!lease.revoked);

        // Revoker transport error also fails closed without suppressing revoke().
        *revoker
            .poll_res
            .lock()
            .map_err(|_| io::Error::other("poisoned"))? =
            Err(FabricError::Transport("crl unreachable".into()));
        assert!(lease.check_for_uid(Time::from_secs(1), me()).is_err());
        assert!(!lease.revoked);

        lease.revoke()?;
        assert!(lease.revoked);
        assert_eq!(
            *provider
                .revoked
                .lock()
                .map_err(|_| io::Error::other("poisoned"))?,
            vec![intent.generation]
        );
        assert_eq!(
            *revoker
                .withdrawn
                .lock()
                .map_err(|_| io::Error::other("poisoned"))?,
            vec![intent.generation]
        );
        Ok(())
    }

    #[test]
    fn revoker_fail_open_allows_transport_error_but_still_rejects_revoked_and_untrusted()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let runtime = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let intent = sample_saved(runtime.path(), 0x8888);
        write_intent_for_uid(dir.path(), &intent, me())?;
        let mut slot = reservation_for_uid(runtime.path(), intent.uid, me())?;
        let tok = format!("{:032x}", intent.generation);
        write_slot_atomic(runtime.path(), intent.uid, &mut slot, me(), tok.as_bytes())?;

        let provider = Arc::new(MockProvider {
            activate_res: Mutex::new(None),
            revoke_res: Mutex::new(Some(Ok(FabricReply::Revoked {
                generation: intent.generation,
            }))),
            revoked: Mutex::new(Vec::new()),
        });
        let revoker = Arc::new(MockRevoker {
            poll_res: Mutex::new(Err(FabricError::Transport("timeout".into()))),
            withdrawn: Mutex::new(Vec::new()),
        });
        let mut lease = Lease {
            intent: intent.clone(),
            dir: dir.path().to_owned(),
            slot,
            revoked: false,
            until: Instant::now() + Duration::from_secs(60),
            next: Instant::now(),
            provider: Arc::clone(&provider) as Arc<dyn FabricProvider>,
            revoker: None,
            revoker_fail_closed: true,
        }
        .with_revoker(Arc::clone(&revoker) as Arc<dyn CredentialRevoker>, false);

        // fail_closed=false permits transport errors without marking revoked.
        lease.check_for_uid(Time::from_secs(1), me())?;
        assert!(!lease.revoked);

        // Explicit external revocation still fails closed when fail_closed=false.
        *revoker
            .poll_res
            .lock()
            .map_err(|_| io::Error::other("poisoned"))? = Ok(RevocationState::Revoked {
            reason: "key compromised".into(),
        });
        let revoked_err = lease.check_for_uid(Time::from_secs(1), me());
        assert!(
            revoked_err
                .err()
                .is_some_and(|e| e.to_string().contains("key compromised"))
        );
        assert!(!lease.revoked);

        // Untrusted revoker binary also fails closed even when fail_closed=false.
        *revoker
            .poll_res
            .lock()
            .map_err(|_| io::Error::other("poisoned"))? =
            Err(FabricError::Untrusted("world-writable revoker".into()));
        let untrusted_err = lease.check_for_uid(Time::from_secs(1), me());
        assert!(
            untrusted_err
                .err()
                .is_some_and(|e| e.to_string().contains("world-writable revoker"))
        );
        assert!(!lease.revoked);

        lease.revoke()?;
        assert!(lease.revoked);
        assert_eq!(
            *revoker
                .withdrawn
                .lock()
                .map_err(|_| io::Error::other("poisoned"))?,
            vec![intent.generation]
        );
        Ok(())
    }

    #[test]
    fn build_revoker_and_subprocess_revoker_wire_through_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        use purr_core::tenant::CredentialWithdrawal;

        let dir = tempfile::tempdir()?;
        let runtime = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let script = dir.path().join("revoker");
        fs::write(&script, "#!/bin/sh\nexit 0\n")?;
        // World-writable mode fails trust::check for both root and non-root callers.
        fs::set_permissions(&script, fs::Permissions::from_mode(0o777))?;

        let mut policy = Policy {
            name: "lab".into(),
            partition: "main".into(),
            domain: "lab.example".into(),
            root: "/image".into(),
            runtime: runtime.path().display().to_string(),
            ca_cert: "/ca.pem".into(),
            ca_key: "/ca.key".into(),
            openssl: "/usr/bin/openssl".into(),
            program: "/usr/libexec/policy".into(),
            fabric: None,
            first: 210_000,
            count: 2,
            seconds: 600,
            withdrawal: None,
        };
        assert!(build_revoker(&policy)?.is_none());

        policy.withdrawal = Some(CredentialWithdrawal {
            program: "relative/revoker".into(),
            timeout_seconds: 5,
            fail_closed: true,
        });
        assert!(build_revoker(&policy).is_err());

        policy.withdrawal = Some(CredentialWithdrawal {
            program: script.display().to_string(),
            timeout_seconds: 5,
            fail_closed: false,
        });
        assert!(build_revoker(&policy).is_err());

        let intent = sample_saved(runtime.path(), 0x9999);
        write_intent_for_uid(dir.path(), &intent, me())?;
        let mut slot = reservation_for_uid(runtime.path(), intent.uid, me())?;
        let tok = format!("{:032x}", intent.generation);
        write_slot_atomic(runtime.path(), intent.uid, &mut slot, me(), tok.as_bytes())?;
        let provider = Arc::new(MockProvider {
            activate_res: Mutex::new(None),
            revoke_res: Mutex::new(Some(Ok(FabricReply::Revoked {
                generation: intent.generation,
            }))),
            revoked: Mutex::new(Vec::new()),
        });
        let sub = Arc::new(SubprocessCredentialRevoker::from_config(
            policy
                .withdrawal
                .as_ref()
                .ok_or_else(|| io::Error::other("missing withdrawal"))?,
        ));
        let mut lease = Lease {
            intent,
            dir: dir.path().to_owned(),
            slot,
            revoked: false,
            until: Instant::now() + Duration::from_secs(60),
            next: Instant::now(),
            provider,
            revoker: None,
            revoker_fail_closed: true,
        }
        .with_revoker(sub, false);

        assert!(lease.check_for_uid(Time::from_secs(1), me()).is_err());
        assert!(!lease.revoked);
        assert!(lease.revoke().is_err());
        assert!(!lease.revoked);
        Ok(())
    }
}
