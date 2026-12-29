//! Tokens: whom a connection speaks for after it has shown one, and what a token cannot be made
//! to do. The controller runs as whoever runs the tests, who is its operator.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::*;
use purr_core::msg::{ErrorCode, JobSel, Reply, Request, SignalScope};
use purr_core::news::NewsFilter;
use purr_core::spec::JobSpec;
use purr_core::time::Span;
use purr_core::view::{Answer, JobFilter, Query};
use purr_ctld::{Settings, TokenSettings};
use purr_net::{ClientMsg, Role, ServerMsg};
use std::os::unix::fs::OpenOptionsExt;

/// A cluster that accepts and makes tokens, with the directory of its key.
fn cluster() -> (Cluster, tempfile::TempDir, PathBuf) {
    cluster_with(|_| {})
}

fn cluster_with(change: impl FnOnce(&mut Settings)) -> (Cluster, tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("jwt_hs256.key");
    write_key(&key, 9);
    let settings = TokenSettings {
        key_file: key.clone(),
        ..TokenSettings::default()
    };
    let cluster = Cluster::with(|s| {
        s.tokens = Some(settings);
        change(s);
    });
    (cluster, dir, key)
}

fn write_key(path: &std::path::Path, byte: u8) {
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    std::io::Write::write_all(&mut file, &[byte; 32]).unwrap();
}

fn me() -> (u32, String) {
    let uid = rustix::process::geteuid().as_raw();
    (uid, purr_sys::user::by_uid(uid).unwrap().name)
}

/// What a connection is told when it asks for a token.
fn mint(
    client: &mut Client,
    user: Option<&str>,
    lifespan: Option<u64>,
    scope: Option<&str>,
) -> Result<String, ErrorCode> {
    client.send(&ClientMsg::MintToken {
        user: user.map(str::to_owned),
        lifespan,
        scope: scope.map(str::to_owned),
    });
    match client.recv() {
        ServerMsg::Token(token) => Ok(token),
        other => Err(refusal(other)),
    }
}

/// A connection that has shown this token and was let in.
fn with_token(cluster: &Cluster, token: &str) -> Client {
    let mut client = cluster.client();
    show(&mut client, token, None);
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    client
}

fn show(client: &mut Client, token: &str, user: Option<&str>) {
    client.send(&ClientMsg::Token {
        token: token.to_owned(),
        user: user.map(str::to_owned),
    });
}

fn visible(client: &mut Client) -> Vec<String> {
    match client.query(Query::Jobs(JobFilter::default())) {
        Answer::Jobs(view) => view.jobs.iter().map(|j| j.spec.name.clone()).collect(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_token_lets_in_as_its_user_and_only_before_anything_else() {
    let (cluster, _dir, _) = cluster();
    let (uid, name) = me();
    let token = mint(&mut cluster.client(), None, None, None).unwrap();
    let mut client = with_token(&cluster, &token);
    client.ping();
    let job = client.queue_job(batch("by token"));
    assert_eq!(client.job(job).spec.cred.uid, uid);

    // Not after anything else, and after a refusal nothing more is done.
    let mut late = cluster.client();
    late.ping();
    show(&mut late, &token, None);
    assert_eq!(refusal(late.recv()), ErrorCode::Authentication);
    let cancel = Request::Cancel {
        jobs: vec![JobSel::job(job)],
        signal: None,
        scope: SignalScope::default(),
    };
    assert!(matches!(late.request(cancel), Reply::Refused(_)));

    // A token that is no good: what follows in the same breath is refused too.
    let mut bad = cluster.client();
    show(&mut bad, "not.a.token", None);
    bad.send(&ClientMsg::Submit {
        spec: Box::new(batch("never")),
        script: Some(b"#!/bin/sh\n".to_vec()),
        env: Vec::new(),
        test: false,
        strict: false,
    });
    assert_eq!(refusal(bad.recv()), ErrorCode::Authentication);
    assert_eq!(refusal(bad.recv()), ErrorCode::Authentication);
    assert!(!visible(&mut cluster.client()).contains(&"never".to_owned()));

    // An operator's own token may speak for itself by name, root's only for others.
    let mut named = cluster.client();
    show(&mut named, &token, Some(&name));
    assert!(matches!(named.recv(), ServerMsg::Done(Ok(()))));
    let roots = mint(&mut cluster.client(), Some("root"), None, None).unwrap();
    let mut as_root = cluster.client();
    show(&mut as_root, &roots, None);
    assert_eq!(refusal(as_root.recv()), ErrorCode::Authentication);
    if uid != 0 {
        let mut proxy = cluster.client();
        show(&mut proxy, &roots, Some(&name));
        assert!(matches!(proxy.recv(), ServerMsg::Done(Ok(()))), "as {name}");
    }
}

#[test]
fn a_token_cannot_make_another_or_outlive_its_key() {
    let (cluster, _dir, key) = cluster();
    let token = mint(&mut cluster.client(), None, Some(600), None).unwrap();
    let mut client = with_token(&cluster, &token);
    assert_eq!(
        mint(&mut client, None, None, None),
        Err(ErrorCode::AccessDenied)
    );
    client.ping();

    // A new key with the same configuration: what was made with the old one is worthless.
    write_key(&key, 10);
    let mut operator = cluster.client();
    operator.send(&ClientMsg::Reconfigure);
    assert!(matches!(operator.recv(), ServerMsg::Done(Ok(()))));
    let mut stale = cluster.client();
    show(&mut stale, &token, None);
    assert_eq!(refusal(stale.recv()), ErrorCode::Authentication);

    // A key that cannot be read leaves the configuration as it was, the old key too.
    std::fs::write(&key, b"short").unwrap();
    operator.send(&ClientMsg::Reconfigure);
    assert!(matches!(operator.recv(), ServerMsg::Done(Err(why)) if why.contains("32 to 4096")));
    write_key(&key, 10);
    let fresh = mint(&mut cluster.client(), None, Some(600), None).unwrap();
    with_token(&cluster, &fresh);
}

#[test]
fn without_the_setting_there_are_no_tokens() {
    let cluster = Cluster::start();
    assert_eq!(
        mint(&mut cluster.client(), None, None, None),
        Err(ErrorCode::Unsupported)
    );
    let mut client = cluster.client();
    show(&mut client, "a.b.c", None);
    assert_eq!(refusal(client.recv()), ErrorCode::Authentication);
}

fn scoped(name: &str, scope: &str) -> JobSpec {
    JobSpec {
        scope: Some(scope.to_owned()),
        ..batch(name)
    }
}

#[test]
fn required_tenants_filter_unscoped_reads_and_refuse_policy_downgrade_on_reload() {
    let (cluster, _dir, _) = cluster_with(|s| {
        let site = &mut s.cluster;
        site.partitions[0].exclusive = true;
        site.params.node.require_tenant = true;
        site.params.node.tenants.push(purr_core::tenant::Policy {
            name: "protected".into(),
            partition: "main".into(),
            domain: "test.invalid".into(),
            root: "/image".into(),
            runtime: "/run/protected".into(),
            ca_cert: "/ca".into(),
            ca_key: "/key".into(),
            openssl: "/openssl".into(),
            program: "/gate".into(),
            first: 210_000,
            count: 8,
            seconds: 900,
            fabric: None,
            withdrawal: None,
        });
    });
    let mut admin = cluster.client();
    let mut request = batch("only-mine");
    request.limit = Some(Span::from_secs(60));
    let id = admin.queue_job(request);
    // An unprivileged controller serves only its own UID. The privileged
    // VM run also covers a different submitting UID.
    let owner = me().0;
    let guest = if owner == 0 { 1001 } else { owner };
    let mut client = purr_net::Conn::new(vouched(&cluster, Role::Client, guest, true));
    let check = |client: &mut purr_net::Conn| {
        let direct = JobFilter {
            jobs: vec![JobSel::job(id)],
            ..JobFilter::default()
        };
        for filter in [JobFilter::default(), direct] {
            client.send(&ClientMsg::Query(Query::Jobs(filter))).unwrap();
            let Some(ServerMsg::Answer(Answer::Jobs(jobs))) = client.recv().unwrap() else {
                panic!("jobs")
            };
            assert_eq!(jobs.jobs.len(), usize::from(guest == owner));
        }
        client.send(&ClientMsg::Query(Query::Accounts)).unwrap();
        assert!(
            matches!(client.recv().unwrap(),Some(ServerMsg::Reply(Reply::Refused(e))) if e.code==ErrorCode::AccessDenied)
        );
    };
    check(&mut client);
    cluster
        .settings
        .lock()
        .unwrap()
        .cluster
        .params
        .node
        .require_tenant = false;
    admin.send(&ClientMsg::Reconfigure);
    assert!(matches!(admin.recv(), ServerMsg::Done(Err(_))));
    check(&mut client);
    assert_eq!(admin.job(id).spec.tenant.as_deref(), Some("protected"));
}

#[test]
fn tenant_tokens_restrict_submission_queries_and_mutations_and_redact_config() {
    use purr_core::cluster::PartitionConfig;
    use purr_core::scope::Limits;
    use purr_core::tenant::Policy;
    let (cluster, _dir, _) = cluster_with(|s| {
        let mut p = PartitionConfig::simple("sandbox", vec!["n1".into()]);
        p.default = false;
        p.exclusive = true;
        s.cluster.partitions.push(p);
        s.cluster.params.node.tenants.push(Policy {
            name: "lab".into(),
            partition: "sandbox".into(),
            domain: "test.invalid".into(),
            root: "/image".into(),
            runtime: "/private".into(),
            ca_cert: "/issuer".into(),
            ca_key: "/hidden".into(),
            openssl: "/openssl".into(),
            program: "/enroll".into(),
            fabric: None,
            first: 210_000,
            count: 4,
            seconds: 900,
            withdrawal: None,
        });
    });
    let mut owner = cluster.client();
    for path in ["wide", "test", "other"] {
        let limits = Limits {
            partitions: if path == "wide" {
                Vec::new()
            } else {
                vec!["sandbox".into()]
            },
            ..Limits::default()
        };
        assert_eq!(
            owner.request(Request::OpenScope {
                path: path.into(),
                limits: Box::new(limits)
            }),
            Reply::Failed(Vec::new())
        );
    }
    assert_eq!(
        mint(&mut owner, None, None, Some("wide")),
        Err(ErrorCode::AccessDenied)
    );
    let token = mint(&mut owner, None, None, Some("test")).unwrap();
    let mut tenant = with_token(&cluster, &token);
    let Answer::Config(config) = tenant.query(Query::Config) else {
        panic!("config")
    };
    let p = &config.params.node.tenants[0];
    assert!(
        p.ca_cert.is_empty() && p.ca_key.is_empty() && p.program.is_empty() && p.runtime.is_empty()
    );
    assert!(matches!(
        tenant.submit(batch("production")),
        Reply::Refused(_)
    ));
    let valid = |name| JobSpec {
        partitions: vec!["sandbox".into()],
        limit: Some(Span::from_secs(10)),
        ..batch(name)
    };
    let other = owner.queue_job(JobSpec {
        scope: Some("other".into()),
        ..valid("sibling")
    });
    let own = tenant.queue_job(valid("allowed"));
    assert_eq!(tenant.job(own).spec.tenant.as_deref(), Some("lab"));
    assert_eq!(visible(&mut tenant), ["allowed"]);
    let stop = |id| Request::Cancel {
        jobs: vec![JobSel::job(id)],
        signal: None,
        scope: SignalScope::Steps,
    };
    assert!(matches!(tenant.request(stop(other)), Reply::Failed(f) if !f.is_empty()));
    assert!(owner.job(other).end.is_none());
    assert_eq!(tenant.request(stop(own)), Reply::Failed(Vec::new()));
}

#[test]
fn a_narrow_token_cannot_share_its_owners_keys_across_scopes() {
    let (cluster, _dir, _) = cluster();
    let mut owner = cluster.client();
    for path in ["fix", "other"] {
        let open = Request::OpenScope {
            path: path.into(),
            limits: Box::default(),
        };
        assert_eq!(owner.request(open), Reply::Failed(Vec::new()));
    }
    let keyed = |key: &str| JobSpec {
        key: Some(key.into()),
        ..batch("keyed")
    };
    let outside = owner.queue_job(keyed("outside"));
    let sibling = owner.queue_job(JobSpec {
        scope: Some("other".into()),
        ..keyed("sibling")
    });
    let token = mint(&mut owner, None, None, Some("fix")).unwrap();
    let mut child = with_token(&cluster, &token);
    for (id, key) in [(outside, "outside"), (sibling, "sibling")] {
        assert_eq!(child.jobs(id), []);
        let history = purr_core::view::HistoryFilter {
            jobs: vec![JobSel::job(id)],
            ..Default::default()
        };
        assert_eq!(child.history(history), []);
        assert!(matches!(
            child.query(Query::Script(id)),
            Answer::Script(None)
        ));
        assert!(
            matches!(child.request(Request::Watch(id)), Reply::Refused(e) if e.code == ErrorCode::InvalidJobId)
        );
        assert!(
            matches!(child.submit(keyed(key)), Reply::Refused(e) if e.code == ErrorCode::AccessDenied)
        );
    }
    let own = child.queue_job(keyed("inside"));
    assert!(
        matches!(child.submit(keyed("inside")), Reply::Submitted { job, known: true, .. } if job == own)
    );
    assert!(matches!(
        child.request(Request::Watch(own)),
        Reply::Event(_)
    ));
    assert_eq!(child.job(own).spec.scope.as_deref(), Some("fix"));
    let wrong = JobSpec {
        scope: Some("other".into()),
        ..keyed("inside")
    };
    assert!(matches!(child.submit(wrong), Reply::Refused(e) if e.code == ErrorCode::AccessDenied));
    assert_eq!(visible(&mut owner).len(), 3);
}

#[test]
fn the_controller_supplies_account_permissions_for_local_and_guest_readers() {
    let (cluster, _dir, _) = cluster();
    let (uid, user) = me();
    let Answer::Accounts(own) = cluster.client().query(Query::Accounts) else {
        panic!("no local catalog");
    };
    assert_eq!(own.reader.as_deref(), Some(user.as_str()));
    assert!(own.operator && own.may_coordinate);
    if uid == 0 {
        return; // A peer cannot speak for root.
    }
    let peer = vouched(&cluster, Role::Client, uid, true);
    let mut guest = purr_net::Conn::new(peer);
    guest.send(&ClientMsg::Query(Query::Accounts)).unwrap();
    let Some(ServerMsg::Answer(Answer::Accounts(other))) = guest.recv().unwrap() else {
        panic!("no guest catalog");
    };
    assert_eq!(other.reader, own.reader);
    assert!(!other.operator && !other.may_coordinate);
    let mut owner = cluster.client();
    let open = Request::OpenScope {
        path: "limited".into(),
        limits: Box::default(),
    };
    assert_eq!(owner.request(open), Reply::Failed(Vec::new()));
    let token = mint(&mut owner, None, None, Some("limited")).unwrap();
    let mut limited = with_token(&cluster, &token);
    limited.send(&ClientMsg::Query(Query::Accounts));
    assert_eq!(refusal(limited.recv()), ErrorCode::AccessDenied);
    limited.ping();
}

#[test]
fn a_narrow_token_sees_and_touches_only_its_scope() {
    let (cluster, _dir, _) = cluster();
    let mut owner = cluster.client();
    for path in ["fix", "other"] {
        let open = Request::OpenScope {
            path: path.into(),
            limits: Box::default(),
        };
        assert_eq!(owner.request(open), Reply::Failed(Vec::new()));
    }
    let outside = owner.queue_job(batch("outside"));
    let elsewhere = owner.queue_job(scoped("elsewhere", "other"));
    let code = mint(&mut cluster.client(), None, None, Some("none"));
    assert_eq!(code, Err(ErrorCode::ScopeUnknown));
    let token = mint(&mut cluster.client(), None, None, Some("fix")).unwrap();

    let mut narrow = with_token(&cluster, &token);
    let inside = narrow.queue_job(batch("inside"));
    assert_eq!(narrow.job(inside).spec.scope.as_deref(), Some("fix"));
    assert_eq!(visible(&mut narrow), ["inside"]);
    for job in [outside, elsewhere] {
        let cancel = Request::Cancel {
            jobs: vec![JobSel::job(job)],
            signal: None,
            scope: SignalScope::default(),
        };
        match narrow.request(cancel) {
            Reply::Failed(failed) => assert!(!failed.is_empty(), "job {job} was cancelled"),
            Reply::Refused(_) => {}
            other => panic!("{other:?}"),
        }
        assert!(owner.job(job).end.is_none());
    }
    assert!(matches!(
        narrow.submit(scoped("leaving", "other")),
        Reply::Refused(_)
    ));
    let open = Request::OpenScope {
        path: "other/below".into(),
        limits: Box::default(),
    };
    assert!(matches!(narrow.request(open), Reply::Refused(_)));
    narrow.send(&ClientMsg::Enter {
        scope: "other".into(),
        job: None,
    });
    assert!(matches!(narrow.recv(), ServerMsg::Reply(Reply::Refused(_))));
    // After that refusal it gets nothing done at all.
    assert!(matches!(narrow.submit(batch("after")), Reply::Refused(_)));

    // A second connection with the same token, and nothing of the operator's rights: nothing to
    // shut down.
    let mut again = with_token(&cluster, &token);
    again.send(&ClientMsg::Shutdown);
    assert!(matches!(again.recv(), ServerMsg::Done(Err(_))));
    assert_eq!(
        mint(&mut again, None, None, None),
        Err(ErrorCode::AccessDenied)
    );

    // When the scope is over, the token is good for nothing.
    assert_eq!(
        owner.request(Request::EndScope("fix".into())),
        Reply::Failed(Vec::new())
    );
    let mut late = cluster.client();
    show(&mut late, &token, None);
    assert!(matches!(late.recv(), ServerMsg::Reply(Reply::Refused(_))));
}

/// Anyone can send rubbish as often as they like; it costs them their connection.
#[test]
fn a_flood_of_bad_tokens_does_not_hold_up_others() {
    let (cluster, _dir, _) = cluster();
    let long = "a.".repeat(1 << 20);
    for i in 0..300 {
        let mut conn = open(&cluster.run_dir(), Role::Client);
        let token = if i % 3 == 0 {
            long.clone()
        } else {
            format!("x.y.{i}")
        };
        conn.send(&ClientMsg::Token { token, user: None }).unwrap();
        let answer: ServerMsg = conn.recv().unwrap().unwrap();
        assert_eq!(refusal(answer), ErrorCode::Authentication);
    }
    cluster.client().ping();
    let token = mint(&mut cluster.client(), None, None, None).unwrap();
    with_token(&cluster, &token).ping();
}

#[test]
fn what_is_asked_of_a_token_is_bounded() {
    let (cluster, _dir, _) = cluster();
    let long = "n".repeat(1 << 20);
    let mut client = cluster.client();
    let refused = mint(&mut client, Some(&long), None, None);
    assert_eq!(refused, Err(ErrorCode::Invalid));
    let refused = mint(&mut client, None, None, Some(&long));
    assert_eq!(refused, Err(ErrorCode::Invalid));
    // Longer than anything is good for is cut to the longest a token can last.
    let ever = mint(&mut client, None, Some(u64::MAX), None).unwrap();
    with_token(&cluster, &ever);
    assert_eq!(
        mint(&mut client, None, Some(0), None),
        Err(ErrorCode::Invalid)
    );
    let mut named = cluster.client();
    show(&mut named, &ever, Some(&long));
    assert_eq!(refusal(named.recv()), ErrorCode::Authentication);
    cluster.client().ping();
}

fn reconfigure(cluster: &Cluster) {
    let mut operator = cluster.client();
    operator.send(&ClientMsg::Reconfigure);
    assert!(matches!(operator.recv(), ServerMsg::Done(Ok(()))));
}

/// What a follower is told next that is not news.
fn after_the_news(follower: &mut Client) -> ServerMsg {
    loop {
        match follower.recv() {
            ServerMsg::Answer(Answer::News(_)) => {}
            other => return other,
        }
    }
}

fn following(cluster: &Cluster, token: &str) -> Client {
    let mut follower = with_token(cluster, token);
    let news = follower.query(Query::News(NewsFilter::default()));
    assert!(matches!(news, Answer::News(_)), "{news:?}");
    follower
}

#[test]
fn an_open_connection_ends_with_its_token() {
    let (cluster, _dir, _) = cluster();
    let token = mint(&mut cluster.client(), None, Some(2), None).unwrap();
    let mut held = with_token(&cluster, &token);
    let mut follower = following(&cluster, &token);
    let mut talking = following(&cluster, &token);
    std::thread::sleep(Duration::from_secs(3));
    // The first thing after its time is that this one speaks.
    talking.send(&ClientMsg::Query(Query::Ping));
    let reply = held.submit(batch("after its time"));
    assert!(matches!(reply, Reply::Refused(_)), "{reply:?}");
    // News from now on is not for it: it hears that it is over.
    cluster.client().queue_job(batch("secret of later"));
    let told = after_the_news(&mut follower);
    assert!(
        matches!(told, ServerMsg::Reply(Reply::Refused(_))),
        "{told:?}"
    );
    // One that says something after its time is refused, and told no news after that.
    let told = after_the_news(&mut talking);
    assert!(
        matches!(told, ServerMsg::Reply(Reply::Refused(_))),
        "{told:?}"
    );
    let patience = Some(Duration::from_secs(2));
    talking.conn.stream().set_read_timeout(patience).unwrap();
    let more = talking.conn.recv::<ServerMsg>();
    assert!(!matches!(more, Ok(Some(_))), "{more:?}");
    assert!(!visible(&mut cluster.client()).contains(&"after its time".to_owned()));
}

#[test]
fn an_open_connection_ends_with_its_key() {
    let (cluster, _dir, key) = cluster();
    let token = mint(&mut cluster.client(), None, Some(600), None).unwrap();
    let mut held = with_token(&cluster, &token);
    let mut follower = following(&cluster, &token);
    // A configuration read again with the same key leaves them be.
    reconfigure(&cluster);
    held.ping();
    write_key(&key, 10);
    reconfigure(&cluster);
    // The follower is told without any news to tell.
    let told = after_the_news(&mut follower);
    assert!(
        matches!(told, ServerMsg::Reply(Reply::Refused(_))),
        "{told:?}"
    );
    let reply = held.submit(batch("after the key changed"));
    assert!(matches!(reply, Reply::Refused(_)), "{reply:?}");
}

#[test]
fn a_new_token_for_a_reused_scope_cannot_read_its_previous_lifetime() {
    use purr_core::news::What;
    let (mut cluster, _dir, _) = cluster_with(|s| s.cluster.params.min_job_age = Span(0));
    let mut owner = cluster.client();
    let open = || Request::OpenScope {
        path: "again".into(),
        limits: Box::default(),
    };
    assert_eq!(owner.request(open()), Reply::Failed(Vec::new()));
    let old = owner.queue_job(scoped("previous", "again"));
    assert_eq!(
        owner.request(Request::EndScope("again".into())),
        Reply::Failed(Vec::new())
    );
    until("the old scope is forgotten", || {
        (owner.request(open()) == Reply::Failed(Vec::new())).then_some(())
    });
    let new = owner.queue_job(scoped("current", "again"));
    let token = mint(&mut owner, None, None, Some("again")).unwrap();
    drop(owner);
    cluster.restart();
    assert_eq!(cluster.client().job(old).spec.name, "previous");
    let mut viewer = with_token(&cluster, &token);
    assert_eq!(viewer.jobs(old), []);
    assert_eq!(viewer.job(new).spec.name, "current");
    assert!(matches!(
        viewer.request(Request::Watch(old)),
        Reply::Refused(_)
    ));
    let records = viewer.history(all_history());
    assert_eq!(records.iter().map(|j| j.id).collect::<Vec<_>>(), [new]);
    let since = NewsFilter {
        since: Some(0),
        ..NewsFilter::default()
    };
    let Answer::News(view) = viewer.query(Query::News(since)) else {
        panic!("expected news")
    };
    let jobs = view.news.iter().filter_map(|n| match &n.what {
        What::Job { id, .. } => Some(*id),
        _ => None,
    });
    assert_eq!(jobs.collect::<Vec<_>>(), [new]);
    assert!(
        !view
            .news
            .iter()
            .any(|n| matches!(&n.what, What::Scope { ended: Some(_), .. }))
    );
}

#[test]
fn a_narrow_token_stays_worthless_when_the_name_of_its_scope_is_used_again() {
    // Ended scopes are remembered for MinJobAge.
    let (cluster, _dir, _) = cluster_with(|s| s.cluster.params.min_job_age = Span::from_secs(1));
    let mut owner = cluster.client();
    let open = || Request::OpenScope {
        path: "fix".into(),
        limits: Box::default(),
    };
    assert_eq!(owner.request(open()), Reply::Failed(Vec::new()));
    let token = mint(&mut cluster.client(), None, None, Some("fix")).unwrap();
    let mut held = with_token(&cluster, &token);
    held.ping();
    let end = Request::EndScope("fix".into());
    assert_eq!(owner.request(end), Reply::Failed(Vec::new()));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        owner.request(open()),
        Reply::Failed(Vec::new()),
        "not forgotten"
    );

    let mut late = cluster.client();
    show(&mut late, &token, None);
    assert_eq!(refusal(late.recv()), ErrorCode::Authentication);
    let reply = held.submit(batch("into the new one"));
    assert!(matches!(reply, Reply::Refused(_)), "{reply:?}");
}

#[test]
fn tenant_pkey_validation_and_hook_redaction_protect_sensitive_paths() {
    use purr_core::cluster::PartitionConfig;
    use purr_core::scope::Limits;
    use purr_core::tenant::{CredentialWithdrawal, FabricKind, PKeyValue, Policy};

    assert!(PKeyValue::parse("0x0123").is_ok());
    assert!(PKeyValue::parse("0x0000").is_err());
    assert!(PKeyValue::parse("0x8000").is_err());

    let mut withdrawal = CredentialWithdrawal {
        program: "/opt/site/private-withdraw".into(),
        timeout_seconds: 5,
        fail_closed: true,
    };
    let rendered = format!("{withdrawal:?}");
    assert!(
        !rendered.contains("/opt/site/private-withdraw"),
        "{rendered}"
    );
    withdrawal.redact();
    assert_eq!(withdrawal.program, "");

    let custom = FabricKind::Custom {
        provider: "/opt/site/private-fabric".into(),
    };
    assert!(!format!("{custom:?}").contains("/opt/site/private-fabric"));

    let (cluster, _dir, _) = cluster_with(|s| {
        let mut p = PartitionConfig::simple("iblab", vec!["n1".into()]);
        p.default = false;
        p.exclusive = true;
        s.cluster.partitions.push(p);
        s.cluster.params.node.tenants.push(Policy {
            name: "ib".into(),
            partition: "iblab".into(),
            domain: "test.invalid".into(),
            root: "/image".into(),
            runtime: "/private-runtime".into(),
            ca_cert: "/issuer".into(),
            ca_key: "/secret-key".into(),
            openssl: "/openssl".into(),
            program: "/secret-program".into(),
            fabric: Some("0x0123".into()),
            first: 210_000,
            count: 4,
            seconds: 900,
            withdrawal: None,
        });
    });
    let mut owner = cluster.client();
    let limits = Limits {
        partitions: vec!["iblab".into()],
        ..Limits::default()
    };
    assert_eq!(
        owner.request(Request::OpenScope {
            path: "ibscope".into(),
            limits: Box::new(limits)
        }),
        Reply::Failed(Vec::new())
    );
    let token = mint(&mut owner, None, None, Some("ibscope")).unwrap();
    let mut tenant = with_token(&cluster, &token);
    let Answer::Config(config) = tenant.query(Query::Config) else {
        panic!("config")
    };
    let policy = &config.params.node.tenants[0];
    assert_eq!(policy.fabric.as_deref(), Some("0x0123"));
    assert!(
        policy.root.is_empty()
            && policy.runtime.is_empty()
            && policy.ca_cert.is_empty()
            && policy.ca_key.is_empty()
            && policy.openssl.is_empty()
            && policy.program.is_empty()
    );
}
