//! Controller-durable UTC recurring jobs (`scrontab`).
//!
//! Schedule evaluation uses a single global [`Timer::Scron`] armed for the earliest
//! next slot across all installed crontabs. Firing advances each entry's watermark
//! atomically with job submission so restarts, forward clock jumps, backward clock
//! steps, and admission failures cannot duplicate jobs or spin.

use std::sync::Arc;

use super::{Caller, Core, Timer};
use crate::event::Event;
use crate::ids::JobId;
use crate::msg::{ApiError, ErrorCode, Reply};
use crate::scron::{Crontab, CrontabEntry, CrontabUpload, ScronChange, TzRule};
use crate::spec::{Cred, JobKind, JobSpec};
use crate::time::Time;

/// Maximum number of recurring entries permitted in one user's crontab.
const MAX_ENTRIES: usize = 256;

/// Maximum byte length of raw crontab text retained for `scrontab -l`.
const MAX_RAW_BYTES: usize = 1 << 20;

/// Maximum byte length of a single entry command line.
const MAX_COMMAND_BYTES: usize = 16 * 1024;

/// Length of one UTC minute in milliseconds.
const MINUTE_MS: i64 = 60_000;

/// Round `time` down to the start of its UTC minute.
const fn floor_minute(time: Time) -> Time {
    Time(time.0.div_euclid(MINUTE_MS).saturating_mul(MINUTE_MS))
}

impl Core {
    fn authorize_crontab(&self, who: &Caller, target: Option<u32>) -> Result<u32, ApiError> {
        if who.guest || who.scoped_token || who.scope.is_some() {
            return Err(ApiError::new(
                ErrorCode::AccessDenied,
                "scrontab requires an unconfined local user",
            ));
        }
        let uid = target.unwrap_or(who.cred.uid);
        if uid == u32::MAX {
            return Err(ApiError::new(ErrorCode::WrongUser, "invalid user id"));
        }
        if uid != who.cred.uid && !self.is_operator(who) {
            return Err(ApiError::new(
                ErrorCode::AccessDenied,
                "only an operator may manage another user's crontab",
            ));
        }
        Ok(uid)
    }

    fn validate_crontab_spec(
        &self,
        who: &Caller,
        target: u32,
        owner_cred: &Cred,
        spec: &mut JobSpec,
    ) -> Result<(), ApiError> {
        if spec.kind != JobKind::Batch {
            return Err(ApiError::new(
                ErrorCode::BatchOnly,
                "scrontab entries must be batch jobs",
            ));
        }
        if spec
            .res
            .extras
            .as_ref()
            .is_some_and(|extras| extras.run_as.is_some())
        {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot specify --uid or --gid",
            ));
        }
        if spec.group.is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot belong to a group",
            ));
        }
        if spec.service.is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot define a service",
            ));
        }
        if spec.tied {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot be tied to a client",
            ));
        }
        if spec.key.is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot set an idempotency key",
            ));
        }
        if spec.begin.is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot set --begin",
            ));
        }
        if spec.dispatch.is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot carry a federation dispatch",
            ));
        }
        if spec.scope.is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot be bound to a scope",
            ));
        }
        if spec.tenant.is_some() {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "scrontab entries cannot specify a tenant",
            ));
        }
        spec.cred = owner_cred.clone();
        spec.res
            .bind_gpu_owner(owner_cred.uid, !self.cfg.params.node.gpu_pools.is_empty());
        if spec.res.policy_nodes().is_some() {
            spec.res.set_extras(|extras| extras.policy_nodes = None);
        }
        if target != who.cred.uid || !self.is_operator(who) {
            spec.nice = spec.nice.max(0);
        }
        Ok(())
    }

    /// Install or replace a user's crontab, initializing every entry watermark to
    /// `floor_minute(self.now)` so installation never fires retroactively.
    pub(super) fn set_crontab(&mut self, who: &Caller, upload: CrontabUpload) -> Reply {
        if !self.cfg.params.scron_enabled {
            return Reply::Refused(ApiError::new(
                ErrorCode::Unsupported,
                "scrontab is disabled (ScronParameters)",
            ));
        }
        let target = match self.authorize_crontab(who, upload.uid) {
            Ok(uid) => uid,
            Err(err) => return Reply::Refused(err),
        };
        if upload.raw.len() > MAX_RAW_BYTES {
            return Reply::Refused(ApiError::new(
                ErrorCode::Invalid,
                "crontab text exceeds 1 MiB",
            ));
        }
        if upload.raw.contains(&0) {
            return Reply::Refused(ApiError::new(
                ErrorCode::Invalid,
                "crontab text cannot contain NUL bytes",
            ));
        }
        if upload.entries.len() > MAX_ENTRIES {
            return Reply::Refused(ApiError::new(
                ErrorCode::Invalid,
                "crontab exceeds maximum entry count",
            ));
        }
        let owner_cred = if target == who.cred.uid {
            who.cred.clone()
        } else {
            // Never carry an operator's uid, gid, or supplementary groups into another user's entry.
            Cred {
                uid: target,
                gid: target,
                groups: Vec::new(),
            }
        };
        let base = floor_minute(self.now);
        let mut entries = Vec::with_capacity(upload.entries.len().min(MAX_ENTRIES));
        for (idx, mut entry) in upload.entries.into_iter().enumerate() {
            if entry.command.is_empty()
                || entry.command.len() > MAX_COMMAND_BYTES
                || entry.command.contains('\0')
            {
                return Reply::Refused(ApiError::new(
                    ErrorCode::Invalid,
                    format!("crontab entry {idx} has an invalid command"),
                ));
            }
            let tz_rule = match TzRule::parse_opt(entry.tz.as_deref()) {
                Ok(rule) => rule,
                Err(err) => {
                    return Reply::Refused(ApiError::new(
                        ErrorCode::Invalid,
                        format!("crontab entry {idx}: {err}"),
                    ));
                }
            };
            if entry
                .schedule
                .next_slot_after_in_tz(base, &tz_rule)
                .is_none()
            {
                return Reply::Refused(ApiError::new(
                    ErrorCode::Invalid,
                    format!("crontab entry {idx} has a schedule that never matches"),
                ));
            }
            if let Err(err) = self.validate_crontab_spec(who, target, &owner_cred, &mut entry.spec)
            {
                return Reply::Refused(err);
            }
            entries.push(CrontabEntry {
                schedule: entry.schedule,
                command: entry.command,
                spec: Arc::new(entry.spec),
                last_slot: Some(base),
                last_job: None,
                tz: entry.tz,
            });
        }
        let crontab = Crontab {
            uid: target,
            raw: upload.raw,
            entries,
            updated_at: self.now,
        };
        self.emit(Event::Crontab(ScronChange::Installed {
            uid: target,
            crontab: Box::new(crontab),
        }));
        self.arm_scron();
        Reply::Failed(Vec::new())
    }

    /// Remove a user's installed crontab (owner or operator only) and re-arm [`Timer::Scron`].
    pub(super) fn remove_crontab(&mut self, who: &Caller, target: Option<u32>) -> Reply {
        let uid = match self.authorize_crontab(who, target) {
            Ok(uid) => uid,
            Err(err) => return Reply::Refused(err),
        };
        if self.st.crontabs.contains_key(&uid) {
            self.emit(Event::Crontab(ScronChange::Removed { uid }));
            self.arm_scron();
        }
        Reply::Failed(Vec::new())
    }

    /// Evaluate due crontab entries once each, advancing `last_slot` to `floor_minute(self.now)`
    /// on both success and admission failure so forward jumps cannot trigger catch-up storms,
    /// backward clocks cannot re-fire completed slots, and failing entries cannot spin.
    pub(super) fn fire_scron(&mut self) {
        if !self.cfg.params.scron_enabled {
            self.arm_scron();
            return;
        }
        let current_minute = floor_minute(self.now);
        let fallback = floor_minute(self.started);
        let mut due: Vec<(u32, u32, Time, JobSpec)> = Vec::new();
        for (&uid, tab) in &self.st.crontabs {
            for (idx, entry) in tab.entries.iter().enumerate() {
                let base = entry.last_slot.unwrap_or(fallback);
                let Ok(tz_rule) = TzRule::parse_opt(entry.tz.as_deref()) else {
                    continue;
                };
                let Some(next) = entry.schedule.next_slot_after_in_tz(base, &tz_rule) else {
                    continue;
                };
                if next <= self.now
                    && let Ok(entry_idx) = u32::try_from(idx)
                {
                    due.push((uid, entry_idx, current_minute, JobSpec::clone(&entry.spec)));
                }
            }
        }
        for (uid, entry_idx, slot, spec) in due {
            if self.out.fatal.is_some() {
                break;
            }
            let still_due = self
                .st
                .crontabs
                .get(&uid)
                .and_then(|tab| tab.entries.get(entry_idx as usize))
                .is_some_and(|item| item.last_slot.is_none_or(|last| slot > last));
            if !still_due {
                continue;
            }
            let job = if spec.cred.uid == uid {
                let owner = Caller::from(spec.cred.clone());
                match self.submit(&owner, spec) {
                    Ok((job_id, _)) => job_id,
                    Err(err) => {
                        self.log(format!(
                            "scrontab entry {entry_idx} for uid {uid} failed admission at {slot:?}: {err}"
                        ));
                        // In the current Format-6 schema, `ScronChange::Fired.job` is `JobId`
                        // rather than `Option<JobId>`. Real job ids start at `>= 1`, so
                        // `JobId(0)` records the failed slot and prevents spin loops.
                        JobId(0)
                    }
                }
            } else {
                self.log(format!(
                    "scrontab entry {entry_idx} for uid {uid} has mismatched owner uid {}",
                    spec.cred.uid
                ));
                JobId(0)
            };
            self.emit(Event::Crontab(ScronChange::Fired {
                uid,
                entry: entry_idx,
                slot,
                job,
            }));
        }
        self.arm_scron();
    }

    /// Replace any armed [`Timer::Scron`] with a single timer for the earliest next slot
    /// across all installed crontabs.
    pub(super) fn arm_scron(&mut self) {
        self.timers.retain(|(_, timer)| *timer != Timer::Scron);
        if !self.cfg.params.scron_enabled {
            return;
        }
        let fallback = floor_minute(self.started);
        let earliest = self
            .st
            .crontabs
            .values()
            .flat_map(|tab| tab.entries.iter())
            .filter_map(|entry| {
                let base = entry.last_slot.unwrap_or(fallback);
                let tz_rule = TzRule::parse_opt(entry.tz.as_deref()).ok()?;
                entry.schedule.next_slot_after_in_tz(base, &tz_rule)
            })
            .min();
        if let Some(at) = earliest {
            self.timer(at, Timer::Scron);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
    use crate::machine::Effect;
    use crate::scron::{CrontabEntryUpload, Schedule};
    use crate::spec::{BatchIdentity, MemReq, Resources};
    use crate::state::State;
    use crate::time::Span;

    const ALICE: u32 = 1000;
    const BOB: u32 = 1001;
    const ROOT: u32 = 0;

    fn test_config(enabled: bool) -> ClusterConfig {
        let mut cfg = ClusterConfig {
            name: "test".into(),
            nodes: vec![NodeConfig::simple("n0", 8, 1, 16_384)],
            partitions: vec![PartitionConfig::simple("main", vec!["n0".into()])],
            ..ClusterConfig::default()
        };
        cfg.params.scron_enabled = enabled;
        cfg
    }

    fn caller(uid: u32) -> Caller {
        Caller::from(Cred {
            uid,
            gid: uid,
            groups: vec![uid],
        })
    }

    fn batch_spec(name: &str) -> JobSpec {
        JobSpec {
            kind: JobKind::Batch,
            name: name.into(),
            limit: Some(Span::from_secs(60)),
            res: Resources {
                ntasks: Some(1),
                cpus_per_task: Some(1),
                mem: Some(MemReq::PerNode(256)),
                ..Resources::default()
            },
            ..JobSpec::default()
        }
    }

    fn upload(
        uid: Option<u32>,
        expr: &str,
        command: &str,
        spec: JobSpec,
    ) -> Result<CrontabUpload, String> {
        let schedule = Schedule::parse(expr).map_err(|err| err.to_string())?;
        Ok(CrontabUpload {
            uid,
            raw: format!("{expr} {command}\n").into_bytes(),
            entries: vec![CrontabEntryUpload {
                schedule,
                command: command.into(),
                spec,
                tz: None,
            }],
        })
    }

    fn scron_timers(core: &Core) -> Vec<Time> {
        core.timers
            .iter()
            .filter_map(|&(at, timer)| (timer == Timer::Scron).then_some(at))
            .collect()
    }

    fn replay_matches(initial: &State, events: &[Event], live: &State) -> Result<(), String> {
        let mut st = initial.clone();
        for event in events {
            st.apply(event).map_err(|err| err.to_string())?;
        }
        if st.crontabs != live.crontabs {
            return Err("replayed crontabs differ from live state".into());
        }
        if st.jobs.len() != live.jobs.len() {
            return Err("replayed job count differs from live state".into());
        }
        Ok(())
    }

    fn refusal_code(reply: &Reply) -> Option<ErrorCode> {
        match reply {
            Reply::Refused(err) => Some(err.code),
            Reply::Submitted { .. }
            | Reply::Estimate { .. }
            | Reply::Reserved(_)
            | Reply::Failed(_)
            | Reply::Event(_)
            | Reply::Accounted(_)
            | Reply::Undone { .. }
            | Reply::Service(_)
            | Reply::Sweep(_)
            | Reply::Dispatch(_)
            | Reply::Federation(_)
            | Reply::Artifact(..)
            | Reply::TriggerSet(_) => None,
        }
    }

    #[test]
    fn initial_install_is_non_retroactive_and_fires_once_per_slot() -> Result<(), String> {
        let start = Time::from_secs(60 * 5 + 30);
        let mut core = Core::new(test_config(true), State::default(), start);
        let initial = core.state().clone();
        let mut log = Vec::new();
        log.extend(core.take().events);

        let reply = core.set_crontab(
            &caller(ALICE),
            upload(None, "* * * * *", "echo tick", batch_spec("tick"))?,
        );
        assert_eq!(reply, Reply::Failed(Vec::new()));
        assert_eq!(
            core.state().crontabs[&ALICE].entries[0].last_slot,
            Some(Time::from_secs(60 * 5))
        );
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 6)]);

        // Firing before the next UTC minute submits nothing.
        core.tick(Time::from_secs(60 * 5 + 59));
        core.fire_scron();
        assert_eq!(core.state().jobs.len(), 0);
        let out = core.take();
        assert_eq!(out.fatal, None);
        log.extend(out.events);

        // At 00:06:00, exactly one job is submitted and re-armed for 00:07:00.
        core.tick(Time::from_secs(60 * 6));
        core.fire_scron();
        let out = core.take();
        assert_eq!(out.fatal, None);
        assert_eq!(core.state().jobs.len(), 1);
        let fired_job = core.state().crontabs[&ALICE].entries[0].last_job;
        assert!(fired_job.is_some_and(|id| id.0 >= 1));
        assert_eq!(
            core.state().crontabs[&ALICE].entries[0].last_slot,
            Some(Time::from_secs(60 * 6))
        );
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 7)]);
        log.extend(out.events);

        // Calling fire_scron again inside the same minute never double-fires.
        core.tick(Time::from_secs(60 * 6 + 59));
        core.fire_scron();
        let out = core.take();
        assert_eq!(out.events, []);
        assert_eq!(core.state().jobs.len(), 1);

        replay_matches(&initial, &log, core.state())
    }

    #[test]
    fn replace_and_remove_refence_entries_and_rearm_timer() -> Result<(), String> {
        let mut core = Core::new(test_config(true), State::default(), Time::from_secs(60 * 5));
        let initial = core.state().clone();
        let mut log = Vec::new();
        log.extend(core.take().events);

        assert_eq!(
            core.set_crontab(
                &caller(ALICE),
                upload(None, "* * * * *", "echo old", batch_spec("old"))?,
            ),
            Reply::Failed(Vec::new())
        );
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 6)]);

        // Replacing with an hourly schedule resets last_slot and cancels the 00:06 slot.
        core.tick(Time::from_secs(60 * 5 + 30));
        assert_eq!(
            core.set_crontab(
                &caller(ALICE),
                upload(None, "0 * * * *", "echo new", batch_spec("new"))?,
            ),
            Reply::Failed(Vec::new())
        );
        assert_eq!(
            core.state().crontabs[&ALICE].entries[0].last_slot,
            Some(Time::from_secs(60 * 5))
        );
        assert_eq!(core.state().crontabs[&ALICE].entries[0].last_job, None);
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 60)]);

        core.tick(Time::from_secs(60 * 6));
        core.fire_scron();
        assert_eq!(core.state().jobs.len(), 0);

        // Removing clears state and timer; repeating removal emits nothing extra.
        assert_eq!(
            core.remove_crontab(&caller(ALICE), None),
            Reply::Failed(Vec::new())
        );
        assert!(!core.state().crontabs.contains_key(&ALICE));
        assert_eq!(scron_timers(&core), []);
        log.extend(core.take().events);

        assert_eq!(
            core.remove_crontab(&caller(ALICE), None),
            Reply::Failed(Vec::new())
        );
        assert_eq!(core.take().events, []);

        core.tick(Time::from_secs(60 * 60));
        core.fire_scron();
        assert_eq!(core.state().jobs.len(), 0);

        replay_matches(&initial, &log, core.state())
    }

    #[test]
    fn forward_jump_fires_at_most_once_with_no_catchup_storm() -> Result<(), String> {
        let mut core = Core::new(test_config(true), State::default(), Time::from_secs(60 * 5));
        assert_eq!(
            core.set_crontab(
                &caller(ALICE),
                upload(None, "* * * * *", "echo jump", batch_spec("jump"))?,
            ),
            Reply::Failed(Vec::new())
        );
        let _ = core.take();

        // Jump 20 minutes forward; only a single job may be submitted.
        core.tick(Time::from_secs(60 * 25 + 30));
        core.fire_scron();
        let out = core.take();
        assert_eq!(out.fatal, None);
        assert_eq!(core.state().jobs.len(), 1);
        assert_eq!(
            core.state().crontabs[&ALICE].entries[0].last_slot,
            Some(Time::from_secs(60 * 25))
        );
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 26)]);

        core.fire_scron();
        assert_eq!(core.take().events, []);
        assert_eq!(core.state().jobs.len(), 1);
        Ok(())
    }

    #[test]
    fn backward_clock_on_restart_never_refires_completed_slot() -> Result<(), String> {
        let mut core = Core::new(test_config(true), State::default(), Time::from_secs(60 * 5));
        assert_eq!(
            core.set_crontab(
                &caller(ALICE),
                upload(None, "* * * * *", "echo clock", batch_spec("clock"))?,
            ),
            Reply::Failed(Vec::new())
        );
        core.tick(Time::from_secs(60 * 10));
        core.fire_scron();
        assert_eq!(core.state().jobs.len(), 1);
        assert_eq!(
            core.state().crontabs[&ALICE].entries[0].last_slot,
            Some(Time::from_secs(60 * 10))
        );

        // Restart with wall clock rolled back three minutes.
        let snapshot = core.state().clone();
        let mut restarted = Core::new(test_config(true), snapshot, Time::from_secs(60 * 7));
        restarted.arm_scron();
        assert_eq!(scron_timers(&restarted), vec![Time::from_secs(60 * 11)]);
        for minute in [7_i64, 9, 10] {
            restarted.tick(Time::from_secs(60 * minute));
            restarted.fire_scron();
            assert_eq!(restarted.state().jobs.len(), 1);
            assert_eq!(
                restarted.state().crontabs[&ALICE].entries[0].last_slot,
                Some(Time::from_secs(60 * 10))
            );
        }

        // Only minute 11 triggers a new job.
        restarted.tick(Time::from_secs(60 * 11));
        restarted.fire_scron();
        assert_eq!(restarted.state().jobs.len(), 2);
        Ok(())
    }

    #[test]
    fn admission_failure_advances_last_slot_without_spinning() -> Result<(), String> {
        let mut core = Core::new(test_config(true), State::default(), Time::from_secs(60 * 5));
        let mut bad = batch_spec("bad-part");
        bad.partitions = vec!["nonexistent".into()];
        assert_eq!(
            core.set_crontab(&caller(ALICE), upload(None, "* * * * *", "echo fail", bad)?),
            Reply::Failed(Vec::new())
        );
        let _ = core.take();

        core.tick(Time::from_secs(60 * 6));
        core.fire_scron();
        let out = core.take();
        assert_eq!(out.fatal, None);
        assert_eq!(core.state().jobs.len(), 0);
        assert!(out.effects.iter().any(|eff| matches!(eff, Effect::Log(_))));
        assert_eq!(
            core.state().crontabs[&ALICE].entries[0].last_slot,
            Some(Time::from_secs(60 * 6))
        );
        assert_eq!(
            core.state().crontabs[&ALICE].entries[0].last_job,
            Some(JobId(0))
        );
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 7)]);

        // Re-evaluating at the same minute must not emit or log again.
        core.fire_scron();
        let again = core.take();
        assert_eq!(again.events, []);
        assert_eq!(again.effects, []);
        Ok(())
    }

    #[test]
    fn restart_recovery_commits_submission_and_watermark_atomically() -> Result<(), String> {
        let mut core = Core::new(test_config(true), State::default(), Time::from_secs(60 * 5));
        let mut replayed = core.state().clone();
        for event in core.take().events {
            replayed.apply(&event).map_err(|err| err.to_string())?;
        }
        assert_eq!(
            core.set_crontab(
                &caller(ALICE),
                upload(None, "* * * * *", "echo persist", batch_spec("persist"))?,
            ),
            Reply::Failed(Vec::new())
        );
        for event in core.take().events {
            replayed.apply(&event).map_err(|err| err.to_string())?;
        }

        core.tick(Time::from_secs(60 * 6));
        core.fire_scron();
        let batch = core.take();
        assert_eq!(batch.fatal, None);
        let has_submit = batch
            .events
            .iter()
            .any(|event| matches!(event, Event::Submitted { .. }));
        let has_fired = batch
            .events
            .iter()
            .any(|event| matches!(event, Event::Crontab(ScronChange::Fired { .. })));
        assert!(has_submit && has_fired);
        for event in &batch.events {
            replayed.apply(event).map_err(|err| err.to_string())?;
        }

        let mut recovered = Core::new(test_config(true), replayed, Time::from_secs(60 * 6 + 15));
        recovered.arm_scron();
        let _ = recovered.take();
        assert_eq!(scron_timers(&recovered), vec![Time::from_secs(60 * 7)]);
        recovered.fire_scron();
        assert_eq!(recovered.take().events, []);
        assert_eq!(recovered.state().jobs.len(), 1);
        Ok(())
    }

    #[test]
    fn auth_scope_feature_flag_and_forbidden_fields_are_rejected() -> Result<(), String> {
        // Feature flag disabled.
        let mut disabled = Core::new(
            test_config(false),
            State::default(),
            Time::from_secs(60 * 5),
        );
        assert_eq!(
            refusal_code(&disabled.set_crontab(
                &caller(ALICE),
                upload(None, "* * * * *", "echo off", batch_spec("off"))?,
            )),
            Some(ErrorCode::Unsupported)
        );

        let mut core = Core::new(test_config(true), State::default(), Time::from_secs(60 * 5));
        let guest = Caller {
            guest: true,
            ..caller(ALICE)
        };
        let scoped = Caller {
            scope: Some("agent/run".into()),
            ..caller(ALICE)
        };
        let token = Caller {
            scoped_token: true,
            ..caller(ALICE)
        };
        for denied in [guest, scoped, token] {
            assert_eq!(
                refusal_code(&core.set_crontab(
                    &denied,
                    upload(None, "* * * * *", "echo no", batch_spec("no"))?,
                )),
                Some(ErrorCode::AccessDenied)
            );
            assert_eq!(
                refusal_code(&core.remove_crontab(&denied, None)),
                Some(ErrorCode::AccessDenied)
            );
        }

        // Non-operator cannot install or remove another user's crontab.
        assert_eq!(
            refusal_code(&core.set_crontab(
                &caller(ALICE),
                upload(Some(BOB), "* * * * *", "echo no", batch_spec("no"))?,
            )),
            Some(ErrorCode::AccessDenied)
        );
        assert_eq!(
            refusal_code(&core.remove_crontab(&caller(ALICE), Some(BOB))),
            Some(ErrorCode::AccessDenied)
        );

        // Operator installing for Bob overwrites cred to Bob, never root.
        let mut root_spec = batch_spec("for-bob");
        root_spec.cred = Cred {
            uid: ROOT,
            gid: ROOT,
            groups: vec![0, 42],
        };
        assert_eq!(
            core.set_crontab(
                &caller(ROOT),
                upload(Some(BOB), "* * * * *", "echo bob", root_spec)?,
            ),
            Reply::Failed(Vec::new())
        );
        let stored_cred = &core.state().crontabs[&BOB].entries[0].spec.cred;
        assert_eq!(stored_cred.uid, BOB);
        assert_eq!(stored_cred.gid, BOB);
        assert_eq!(stored_cred.groups, []);

        // Forbidden spec fields.
        let mut run_as = batch_spec("run-as");
        run_as.res.set_extras(|extras| {
            extras.run_as = Some(Box::new(BatchIdentity {
                user: Some("root".into()),
                group: None,
            }));
        });
        let mut grouped = batch_spec("grouped");
        grouped.group = Some(crate::spec::Group {
            first: JobId(1),
            count: 2,
        });
        let mut service = batch_spec("service");
        service.service = Some(crate::service::Plan {
            replicas: 1,
            spares: 0,
            capacity: 1,
            elastic: false,
        });
        let mut tied = batch_spec("tied");
        tied.tied = true;
        let mut keyed = batch_spec("keyed");
        keyed.key = Some("idem".into());
        let mut begun = batch_spec("begun");
        begun.begin = Some(Time::from_secs(600));
        let mut non_batch = batch_spec("run");
        non_batch.kind = JobKind::Run;

        for (bad_spec, expected) in [
            (run_as, ErrorCode::Invalid),
            (grouped, ErrorCode::Invalid),
            (service, ErrorCode::Invalid),
            (tied, ErrorCode::Invalid),
            (keyed, ErrorCode::Invalid),
            (begun, ErrorCode::Invalid),
            (non_batch, ErrorCode::BatchOnly),
        ] {
            assert_eq!(
                refusal_code(&core.set_crontab(
                    &caller(ALICE),
                    upload(None, "* * * * *", "echo bad", bad_spec)?,
                )),
                Some(expected)
            );
        }

        // Impossible calendar date is rejected.
        assert_eq!(
            refusal_code(&core.set_crontab(
                &caller(ALICE),
                upload(None, "0 0 31 2 *", "echo never", batch_spec("never"))?,
            )),
            Some(ErrorCode::Invalid)
        );
        Ok(())
    }

    #[test]
    fn arm_scron_tracks_earliest_slot_across_users() -> Result<(), String> {
        let mut core = Core::new(test_config(true), State::default(), Time::from_secs(60));
        assert_eq!(
            core.set_crontab(
                &caller(ALICE),
                upload(None, "0 * * * *", "echo alice", batch_spec("alice"))?,
            ),
            Reply::Failed(Vec::new())
        );
        assert_eq!(
            core.set_crontab(
                &caller(BOB),
                upload(None, "*/5 * * * *", "echo bob", batch_spec("bob"))?,
            ),
            Reply::Failed(Vec::new())
        );
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 5)]);

        core.tick(Time::from_secs(60 * 5));
        core.fire_scron();
        assert_eq!(core.state().jobs.len(), 1);
        assert_eq!(
            core.state().jobs.iter().next().map(|j| j.spec.cred.uid),
            Some(BOB)
        );
        assert_eq!(scron_timers(&core), vec![Time::from_secs(60 * 10)]);
        Ok(())
    }
}
