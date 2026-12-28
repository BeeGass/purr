//! Store and serve `scrontab` uploads and raw crontab text with quota accounting.

use purr_core::machine::Caller;
use purr_core::msg::{ApiError, ErrorCode};
use purr_core::scron::CrontabUpload;
use purr_core::spec::JobKind;
use purr_core::view::Answer;
use purr_net::ServerMsg;

use super::{MAX_FILE, Server, Size, refused, within_bounds};

/// Maximum byte length of raw crontab text accepted from a client.
const MAX_CRONTAB_RAW: usize = 1 << 20;

/// Maximum number of recurring entries accepted in one upload.
const MAX_CRONTAB_ENTRIES: usize = 256;

/// Maximum byte length of a single crontab command line.
const MAX_COMMAND_BYTES: usize = 16 * 1024;

impl Server {
    /// Validate, quota-check, and persist the script and environment blobs for
    /// an uploaded crontab's entries.
    ///
    /// Client-supplied `spec.script` and `spec.env` blob ids are never trusted or
    /// reused: this handler synthesizes each entry's `/bin/sh` wrapper script from
    /// `entry.command` and stores an empty environment blob. Raw crontab text is
    /// held inline on `Crontab::raw`, so no unreferenced text blob is written.
    pub(super) fn store_crontab_blobs(
        &mut self,
        caller: &Caller,
        upload: &mut CrontabUpload,
    ) -> Result<(), ApiError> {
        if !self.core.config().params.scron_enabled {
            return Err(ApiError::new(
                ErrorCode::Unsupported,
                "scrontab is disabled (ScronParameters)",
            ));
        }
        if caller.guest || caller.scoped_token || caller.scope.is_some() {
            return Err(ApiError::new(
                ErrorCode::AccessDenied,
                "scrontab requires an unconfined local user",
            ));
        }
        let target = upload.uid.unwrap_or(caller.cred.uid);
        if target == u32::MAX {
            return Err(ApiError::new(ErrorCode::WrongUser, "invalid user id"));
        }
        if target != caller.cred.uid && !self.core.is_operator(caller) {
            return Err(ApiError::new(
                ErrorCode::AccessDenied,
                "only an operator may manage another user's crontab",
            ));
        }
        if upload.raw.len() > MAX_CRONTAB_RAW || upload.raw.contains(&0) {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "crontab text must be at most 1 MiB without NUL bytes",
            ));
        }
        if upload.entries.len() > MAX_CRONTAB_ENTRIES {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "crontab exceeds maximum entry count",
            ));
        }
        let mut descriptions = upload.raw.len() as u64;
        let mut files = upload.raw.len() as u64;
        let mut scripts = Vec::with_capacity(upload.entries.len().min(MAX_CRONTAB_ENTRIES));
        for entry in &mut upload.entries {
            if entry.command.is_empty()
                || entry.command.len() > MAX_COMMAND_BYTES
                || entry.command.contains('\0')
            {
                return Err(ApiError::new(
                    ErrorCode::Invalid,
                    "crontab entry has an empty, oversized, or NUL-containing command",
                ));
            }
            if entry.spec.kind != JobKind::Batch {
                return Err(ApiError::new(
                    ErrorCode::BatchOnly,
                    "scrontab entries must be batch jobs",
                ));
            }
            let script = format!("#!/bin/sh\n{}\n", entry.command).into_bytes();
            if script.len() > MAX_FILE {
                return Err(ApiError::new(
                    ErrorCode::Invalid,
                    "crontab entry script is larger than 4 MiB",
                ));
            }
            let spec_bytes = within_bounds(&self.core, &mut entry.spec, Some(&script), &[])
                .map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
            descriptions = descriptions.saturating_add(spec_bytes as u64);
            files = files.saturating_add(script.len() as u64);
            scripts.push(script);
        }
        if !self.core.is_operator(caller) {
            self.take_up(
                target,
                Size {
                    descriptions,
                    files,
                },
            )?;
        }
        if !scripts.is_empty() {
            let env_blob = self.store.put_blob(&[]);
            for (entry, script) in upload.entries.iter_mut().zip(scripts) {
                entry.spec.script = Some(self.store.put_blob(&script));
                entry.spec.env = env_blob;
            }
            self.stored = true;
        }
        Ok(())
    }

    /// Answer `Query::Crontab(target)` for the owner or an operator.
    ///
    /// In the current Format-6 schema, raw crontab text is held inline on
    /// `Crontab::raw` rather than by `BlobId`, so this returns a clone of `raw`
    /// after checking caller authorization.
    pub(super) fn read_crontab(&self, caller: &Caller, target: Option<u32>) -> ServerMsg {
        if caller.guest || caller.scoped_token || caller.scope.is_some() {
            return refused(
                ErrorCode::AccessDenied,
                "scrontab requires an unconfined local user",
            );
        }
        let uid = target.unwrap_or(caller.cred.uid);
        if uid == u32::MAX {
            return refused(ErrorCode::WrongUser, "invalid user id");
        }
        if uid != caller.cred.uid && !self.core.is_operator(caller) {
            return refused(
                ErrorCode::AccessDenied,
                "only an operator may read another user's crontab",
            );
        }
        let raw = self
            .core
            .state()
            .crontabs
            .get(&uid)
            .map(|tab| tab.raw.clone());
        ServerMsg::Answer(Answer::Crontab(raw))
    }
}
