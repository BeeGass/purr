//! Only the server can admit a protected workload and scope its credentials.

use super::*;

fn policy() -> ClusterConfig {
    let mut cfg = config(1);
    let mut lab = PartitionConfig::simple("sandbox", vec!["n0".into()]);
    lab.default = false;
    lab.exclusive = true;
    cfg.partitions.push(lab);
    cfg.params.node.tenants.push(crate::tenant::Policy {
        name: "research".into(),
        partition: "sandbox".into(),
        domain: "lab.example".into(),
        root: "/image".into(),
        runtime: "/runtime".into(),
        ca_cert: "/cert".into(),
        ca_key: "/key".into(),
        openssl: "/openssl".into(),
        program: "/policy".into(),
        first: 210_000,
        count: 8,
        seconds: 900,
        fabric: None,
        withdrawal: None,
    });
    cfg
}

fn protected() -> JobSpec {
    JobSpec {
        partitions: vec!["sandbox".into()],
        hold: true,
        ..batch(1)
    }
}

fn token(scope: &str) -> Caller {
    Caller {
        scoped_token: true,
        scope_opened: Some(Time(0)),
        ..confined(scope)
    }
}

#[test]
fn an_explicit_tenant_cannot_be_substituted_or_dropped() {
    let mut w = World::with(policy());
    let requested = |mut job: JobSpec, name: &str| {
        job.res.set_extras(|e| e.require_tenant = Some(name.into()));
        job
    };
    assert_eq!(
        w.refuse(requested(batch(1), "research")),
        ErrorCode::PartitionAccess
    );
    assert_eq!(
        w.refuse(requested(protected(), "wrong")),
        ErrorCode::PartitionAccess
    );
    let id = w.submit(requested(protected(), "research"));
    w.restart();
    assert_eq!(w.job(id).spec.tenant.as_deref(), Some("research"));
    assert_eq!(w.job(id).spec.res.required_tenant(), Some("research"));
    let mut unprotected = policy();
    unprotected.params.node.tenants.clear();
    w.input(Input::Configured(Box::new(unprotected)));
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert!(!w.job(id).holds_resources());
    assert_eq!(w.state(id), (JobState::Pending, Reason::PartitionDown));
    w.input(Input::Configured(Box::new(policy())));
    assert_eq!(w.state(id).0, JobState::Running);
}

#[test]
fn even_an_operator_cannot_move_another_users_tenant_jobs() {
    let mut cfg = policy();
    cfg.params.enable_user_top = true;
    let mut w = World::with(cfg);
    w.submit(batch(32));
    let spec = || JobSpec {
        hold: false,
        ..protected()
    };
    let first = w.submit(spec());
    let last = w.submit(spec());
    let request = || Request::Top(sel(last));
    assert_eq!(
        failed(&w.ask(ROOT, request())),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(
        failed(&w.ask(OTHER, request())),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(USER, request()), OK);
    assert!(w.job(last).priority > w.job(first).priority);
}

#[test]
fn required_tenants_deny_plain_admission_and_cross_user_observation() {
    let mut cfg = policy();
    cfg.params.node.require_tenant = true;
    let mut w = World::with(cfg);
    for who in [USER, ROOT] {
        let mut requested = batch(1);
        requested.tenant = Some("research".into());
        assert_eq!(
            failed(&w.ask(who, Request::Submit(Box::new(requested)))),
            Some(ErrorCode::PartitionAccess)
        );
    }
    let id = w.submit(protected());
    assert_eq!(
        failed(&w.ask(OTHER, Request::Watch(id))),
        Some(ErrorCode::InvalidJobId)
    );
    assert_eq!(
        failed(&w.ask(OTHER, cancel(id))),
        Some(ErrorCode::AccessDenied)
    );
    w.restart();
    assert_eq!(w.ask(USER, cancel(id)), OK);
}

#[test]
fn tenant_assignment_survives_replay_and_cannot_be_downgraded_or_forged() {
    let mut w = World::with(policy());
    let ordinary = w.submit(JobSpec {
        tenant: Some("research".into()),
        ..batch(1)
    });
    assert_eq!(w.job(ordinary).spec.tenant, None);
    let id = w.submit(protected());
    let bytes = postcard::to_stdvec(w.core.state()).unwrap();
    w.core.st = postcard::from_bytes(&bytes).unwrap();
    w.restart();
    assert_eq!(w.job(id).spec.tenant.as_deref(), Some("research"));
    let move_out = Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Partitions(vec!["main".into()])],
    };
    assert_eq!(
        failed(&w.ask(USER, move_out)),
        Some(ErrorCode::PartitionAccess)
    );
    let extend = Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(Span::from_secs(901))],
    };
    assert_eq!(failed(&w.ask(ROOT, extend)), Some(ErrorCode::TimeLimit));
    let mut cfg = policy();
    cfg.params.node.tenants.clear();
    let w = w.reconfigure(cfg, true);
    assert!(
        crate::tenant::selected(
            &w.core.config().params.node.tenants,
            "sandbox",
            w.job(id).spec.tenant.as_deref()
        )
        .is_err()
    );
}

#[test]
fn a_tenant_scope_can_only_control_its_own_protected_descendants() {
    let mut w = World::with(policy());
    let limited = || Limits {
        partitions: vec!["sandbox".into()],
        ..Limits::default()
    };
    w.open("wide", Limits::default());
    w.open("team", limited());
    w.open("team/tool", Limits::default());
    w.open("other", limited());
    assert!(!w.core.token_scope_allowed(USER, "wide"));
    assert!(w.core.token_scope_allowed(USER, "team/tool"));
    let submit = |spec| Request::Submit(Box::new(spec));
    assert_eq!(
        failed(&w.ask_as(2, token("wide"), submit(protected()))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(
        failed(&w.ask_as(3, token("team"), submit(batch(1)))),
        Some(ErrorCode::PartitionAccess)
    );
    let Reply::Submitted { job, .. } =
        w.ask_as(3, token("team"), submit(within("team/tool", protected())))
    else {
        panic!("its descendant");
    };
    let sibling = w.submit_to("other", protected());
    assert_eq!(
        failed(&w.ask_as(3, token("team"), cancel(sibling))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(
        failed(&w.ask_as(3, token("team"), Request::Watch(sibling))),
        Some(ErrorCode::InvalidJobId)
    );
    assert_eq!(w.ask_as(3, token("team"), cancel(job)), OK);
    assert_eq!(w.state(sibling).0, JobState::Pending);
}

#[test]
fn extending_a_live_job_never_outlasts_its_certificate() {
    let mut w = World::with(policy());
    let id = w.submit(JobSpec {
        hold: false,
        ..protected()
    });
    assert_eq!(w.state(id).0, JobState::Running);
    let limit = |seconds| Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(Span::from_secs(seconds))],
    };
    assert_eq!(failed(&w.ask(ROOT, limit(601))), Some(ErrorCode::TimeLimit));
    assert_eq!(w.ask(USER, limit(599)), OK);
}

#[test]
fn a_policy_cannot_grant_an_incompatible_request() {
    let mut w = World::with(policy());
    assert_eq!(
        w.refuse(JobSpec {
            kind: JobKind::Alloc,
            ..protected()
        }),
        ErrorCode::Invalid
    );
    assert_eq!(
        w.refuse(JobSpec {
            throwaway: true,
            ..protected()
        }),
        ErrorCode::Invalid
    );
    assert_eq!(
        w.refuse(JobSpec {
            partitions: vec!["sandbox".into(), "main".into()],
            ..protected()
        }),
        ErrorCode::PartitionAccess
    );
    assert_eq!(
        w.refuse(JobSpec {
            limit: Some(Span::from_secs(901)),
            ..protected()
        }),
        ErrorCode::TimeLimit
    );
}

#[test]
fn pkey_value_validates_ib_range_and_membership_rules() {
    use crate::tenant::{PKeyError, PKeyMembership, PKeyValue};

    assert_eq!(PKeyValue::new(0), None);
    assert_eq!(PKeyValue::new(0x8000), None);
    assert_eq!(PKeyValue::new(0xffff), None);
    let min = PKeyValue::parse("0x0001").unwrap();
    let max = PKeyValue::parse("0x7fff").unwrap();
    assert_eq!(min.get(), 1);
    assert_eq!(max.get(), 0x7fff);
    assert_eq!(PKeyValue::parse("42").unwrap().to_string(), "0x002a");
    assert_eq!(PKeyValue::parse(""), Err(PKeyError::Empty));
    assert_eq!(PKeyValue::parse("0x"), Err(PKeyError::InvalidSyntax));
    assert_eq!(PKeyValue::parse("0x10000"), Err(PKeyError::InvalidSyntax));
    assert_eq!(PKeyValue::parse("0"), Err(PKeyError::OutOfRange(0)));
    assert_eq!(
        PKeyValue::parse("0x8000"),
        Err(PKeyError::OutOfRange(0x8000))
    );
    assert_eq!(PKeyValue::parse("32768"), Err(PKeyError::OutOfRange(32768)));

    assert_eq!(min.with_membership(PKeyMembership::Full), 0x8001);
    assert_eq!(min.with_membership(PKeyMembership::Limited), 0x0001);
    assert_eq!(
        PKeyValue::from_member_entry(0x8123),
        Some((PKeyValue::new(0x0123).unwrap(), PKeyMembership::Full))
    );
    assert_eq!(
        PKeyValue::from_member_entry(0x0123),
        Some((PKeyValue::new(0x0123).unwrap(), PKeyMembership::Limited))
    );
    assert_eq!(PKeyValue::from_member_entry(0x8000), None);

    assert!(PKeyMembership::Full.can_communicate_with(PKeyMembership::Full));
    assert!(PKeyMembership::Full.can_communicate_with(PKeyMembership::Limited));
    assert!(PKeyMembership::Limited.can_communicate_with(PKeyMembership::Full));
    assert!(!PKeyMembership::Limited.can_communicate_with(PKeyMembership::Limited));

    let wire = postcard::to_stdvec(&max).unwrap();
    assert_eq!(postcard::from_bytes::<PKeyValue>(&wire).unwrap(), max);
    let bad_wire = postcard::to_stdvec(&0x8001_u16).unwrap();
    assert!(postcard::from_bytes::<PKeyValue>(&bad_wire).is_err());
}

#[test]
fn fabric_kind_withdrawal_and_request_redact_sensitive_paths() {
    use crate::tenant::{CredentialWithdrawal, FabricKind, FabricOp, FabricReply, FabricRequest};

    let mut custom = FabricKind::Custom {
        provider: "/opt/secret/fabric-hook".into(),
    };
    let dbg = format!("{custom:?}");
    assert!(!dbg.contains("/opt/secret/fabric-hook"), "{dbg}");
    assert!(dbg.contains("<redacted>"), "{dbg}");
    assert!(custom.valid());
    custom.redact();
    assert_eq!(
        custom,
        FabricKind::Custom {
            provider: String::new()
        }
    );

    let mut withdrawal = CredentialWithdrawal {
        program: "/etc/purr/secret-revoker".into(),
        timeout_seconds: 5,
        fail_closed: true,
    };
    assert!(withdrawal.valid());
    let wdbg = format!("{withdrawal:?}");
    assert!(!wdbg.contains("/etc/purr/secret-revoker"), "{wdbg}");
    assert!(wdbg.contains("<redacted>"), "{wdbg}");
    withdrawal.redact();
    assert_eq!(withdrawal.program, "");
    assert!(!withdrawal.valid());

    let req = FabricRequest {
        op: FabricOp::Activate,
        generation: 0xbeef,
        uri: "spiffe://lab.example/purr/research/job/1/attempt/0/node/0/0000000000000000000000000000beef".into(),
        uid: 210_000,
        end: 1000,
        fabric: Some("alpha".into()),
        kind: Some(FabricKind::LocalGateway {
            gateway: "alpha".into(),
        }),
        namespace: Some("/proc/42/fd/9".into()),
        cert_path: "/run/purr/lease-beef/svid.pem".into(),
    };
    assert!(req.valid());
    let rdbg = format!("{req:?}");
    assert!(!rdbg.contains("/proc/42/fd/9"), "{rdbg}");
    assert!(!rdbg.contains("/run/purr/lease-beef/svid.pem"), "{rdbg}");

    assert!(FabricReply::Applied { generation: 7 }.is_ok_for(FabricOp::Activate, 7));
    assert!(!FabricReply::Applied { generation: 8 }.is_ok_for(FabricOp::Activate, 7));
    assert!(FabricReply::Revoked { generation: 7 }.is_ok_for(FabricOp::Revoke, 7));
    assert!(FabricReply::AlreadyRevoked { generation: 7 }.is_ok_for(FabricOp::Revoke, 7));
    assert!(
        FabricReply::StaleIgnored {
            generation: 7,
            current: Some(9),
        }
        .is_ok_for(FabricOp::Revoke, 7)
    );
    assert!(
        !FabricReply::Busy {
            detail: "occupied".into()
        }
        .is_ok_for(FabricOp::Activate, 7)
    );
    assert!(
        !FabricReply::TransportError {
            detail: "timeout".into()
        }
        .is_ok_for(FabricOp::Revoke, 7)
    );
    assert!(
        !FabricReply::PartialActivation {
            detail: "half".into()
        }
        .is_ok_for(FabricOp::Activate, 7)
    );
    assert!(
        !FabricReply::UnsupportedPolicy {
            detail: "bad".into()
        }
        .is_ok_for(FabricOp::Activate, 7)
    );
}
