//! `slurmrestd` against a real controller: the documents, who is believed, the events, and
//! clients that are slow or many.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

mod common;

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use common::{PATIENCE, Site, free_port, until};
use purr_net::json::{self, Value};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

/// A one-node cluster that accepts tokens, with a REST server in front of it.
struct Served {
    site: Site,
    server: Child,
    socket: PathBuf,
    port: u16,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

/// Whether a REST server answers on this socket.
fn alive(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let request = written("GET", "/livez", &[("Connection", "close")], "");
    let mut said = String::new();
    let asked = stream.write_all(request.as_bytes());
    asked
        .and_then(|()| stream.read_to_string(&mut said))
        .is_ok()
        && said.ends_with("LIVE")
}

fn served(options: &[&str]) -> Served {
    serve_site(Site::one_node(""), options)
}

fn serve_site(mut site: Site, options: &[&str]) -> Served {
    let key = site.path("jwt.key");
    let mut file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key)
        .unwrap();
    file.write_all(&[7; 32]).unwrap();
    let conf = std::fs::read_to_string(site.conf()).unwrap();
    let auth = format!(
        "AuthAltTypes=auth/jwt\nAuthAltParameters=jwt_key={}\n",
        key.display()
    );
    std::fs::write(site.conf(), format!("{auth}{conf}")).unwrap();
    site.start("daemon", "a", &[]);
    let socket = site.path("rest.sock");
    let unix = format!("unix:{}", socket.display());
    // Another test may take the port between its choice and the server's taking it.
    let (server, port) = until("the REST server listens", || {
        let port = free_port();
        let tcp = format!("127.0.0.1:{port}");
        let mut args: Vec<&str> = options.to_vec();
        args.extend([unix.as_str(), tcp.as_str()]);
        let mut server = site.spawn_on("a", "slurmrestd", &args);
        // It answers once it listens on all of them, and ends if it cannot.
        let listening = until("the REST server answers or ends", || {
            let ended = server.try_wait().unwrap().is_some();
            (ended || alive(&socket)).then_some(!ended)
        });
        listening.then_some((server, port))
    });
    Served {
        site,
        server,
        socket,
        port,
    }
}

/// An answer.
#[derive(Debug)]
struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        json::parse(self.body.as_bytes()).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }

    /// The text of the first error.
    fn error(&self) -> String {
        let json = self.json();
        let errors = json.get("errors").and_then(Value::as_array).unwrap();
        let first = errors.first().unwrap_or_else(|| panic!("{self:?}"));
        let text = first.get("description").and_then(Value::as_str).unwrap();
        text.to_owned()
    }
}

/// The member at `path`, such as `jobs.0.name`.
fn at<'v>(value: &'v Value, path: &str) -> &'v Value {
    path.split('.').fold(value, |value, part| {
        let found = match part.parse::<usize>() {
            Ok(index) => value.as_array().and_then(|a| a.get(index)),
            Err(_) => value.get(part),
        };
        found.unwrap_or_else(|| panic!("no {part} of {path} in {value:?}"))
    })
}

fn text<'v>(value: &'v Value, path: &str) -> &'v str {
    at(value, path).as_str().unwrap()
}

fn number(value: &Value, path: &str) -> i64 {
    at(value, path).as_i64().unwrap()
}

fn read_answer(reader: &mut impl BufRead) -> Answer {
    let mut head = String::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0, "cut off: {head}");
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    Answer {
        status,
        head,
        body: String::from_utf8(body).unwrap(),
    }
}

/// A request as it is written.
fn written(method: &str, path: &str, fields: &[(&str, &str)], body: &str) -> String {
    let mut out = format!("{method} {path} HTTP/1.1\r\nHost: purr\r\n");
    for (name, value) in fields {
        let _ = write!(out, "{name}: {value}\r\n");
    }
    if !body.is_empty() {
        let _ = write!(out, "Content-Length: {}\r\n", body.len());
    }
    format!("{out}\r\n{body}")
}

fn exchange(stream: impl Read + Write, request: &str) -> Answer {
    let mut reader = BufReader::new(stream);
    reader.get_mut().write_all(request.as_bytes()).unwrap();
    read_answer(&mut reader)
}

impl Served {
    fn unix(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream
    }

    fn tcp(&self) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream
    }

    /// A request over the Unix socket, where the kernel says who asks.
    fn call(&self, method: &str, path: &str, body: &str) -> Answer {
        exchange(self.unix(), &written(method, path, &[], body))
    }

    fn get(&self, path: &str) -> Answer {
        self.call("GET", path, "")
    }

    /// The document of a request that must work.
    #[track_caller]
    fn ok(&self, method: &str, path: &str, body: &str) -> Value {
        let answer = self.call(method, path, body);
        assert_eq!(answer.status, 200, "{method} {path}: {answer:?}");
        answer.json()
    }

    /// A request over TCP with a token.
    fn with_token(&self, token: &str, method: &str, path: &str, body: &str) -> Answer {
        let fields = [("X-SLURM-USER-TOKEN", token)];
        exchange(self.tcp(), &written(method, path, &fields, body))
    }

    fn token(&self, args: &[&str]) -> String {
        let mut all = vec!["token"];
        all.extend_from_slice(args);
        let said = self.site.text("scontrol", &all);
        said.trim().strip_prefix("SLURM_JWT=").unwrap().to_owned()
    }

    fn directory(&self) -> String {
        self.site.dir.path().display().to_string()
    }

    /// The body of a submission of `script` under `name`.
    fn submission(&self, name: &str, script: &str, more: &str) -> String {
        let directory = self.directory();
        let script = script.replace('\n', "\\n").replace('"', "\\\"");
        format!(
            r#"{{"script": "{script}", "job": {{"name": "{name}",
                "environment": ["PATH=/usr/bin:/bin", "GREETING=hello"],
                "current_working_directory": "{directory}"{more}}}}}"#
        )
    }

    /// Submits and returns the id.
    #[track_caller]
    fn submit(&self, name: &str, script: &str, more: &str) -> i64 {
        let body = self.submission(name, script, more);
        let answer = self.ok("POST", "/slurm/v0.0.44/job/submit", &body);
        assert_eq!(text(&answer, "step_id"), "batch");
        number(&answer, "job_id")
    }

    fn state(&self, id: i64) -> String {
        let answer = self.ok("GET", &format!("/slurm/v0.0.44/job/{id}"), "");
        text(&answer, "jobs.0.job_state.0").to_owned()
    }
}

fn me() -> String {
    let uid = rustix::process::geteuid().as_raw();
    purr_sys::user::by_uid(uid).unwrap().name
}

#[test]
fn explicit_quantities_and_patterns_are_scoped_to_the_http_caller() {
    let served = served(&[]);
    let fields = r#", "hold":true, "time_limit":"0.001h56.4s", "memory_per_node":".5GiB",
        "partition":"ma?n", "required_nodes":["*"], "kill_warning_signal":"USR1", "kill_warning_delay":"1.5m""#;
    let id = served.submit("unit-01", "#!/bin/sh\ntrue\n", fields);
    let path = format!("/slurm/v0.0.44/job/{id}");
    let job = served.ok("GET", &path, "");
    assert_eq!(number(&job, "jobs.0.time_limit.number"), 1);
    assert_eq!(number(&job, "jobs.0.memory_per_node.number"), 512);
    served.ok("POST", &path, r#"{"time_limit":"1h30m"}"#);
    assert_eq!(
        number(&served.ok("GET", &path, ""), "jobs.0.time_limit.number"),
        90
    );
    let all = served.ok("GET", "/slurm/v0.0.44/partition/ma*", "");
    assert_eq!(text(&all, "partitions.0.name"), "main");
    assert_eq!(
        served
            .call("DELETE", "/slurm/v0.0.44/jobs", r#"{"job_name":"unit-*"}"#)
            .status,
        400
    );
    assert_eq!(
        served
            .call("POST", &path, r#"{"partition":"*","hold":false}"#)
            .status,
        400
    );
    assert_eq!(served.state(id), "PENDING");
    served.ok("DELETE", &path, "");
}

#[test]
fn jobs_are_submitted_listed_changed_and_cancelled_over_http() {
    let served = served(&[]);
    let script = "#!/bin/sh\necho \"$GREETING from $SLURM_JOB_NAME in $PWD\"\n";
    let id = served.submit("rested", script, "");
    served.site.finish(&id.to_string());
    let output = served.site.path(&format!("slurm-{id}.out"));
    let said = std::fs::read_to_string(&output).unwrap();
    let directory = served.directory();
    assert_eq!(said, format!("hello from rested in {directory}\n"));

    let job = served.ok("GET", &format!("/slurm/v0.0.44/job/{id}"), "");
    assert_eq!(number(&job, "jobs.0.job_id"), id);
    assert_eq!(text(&job, "jobs.0.name"), "rested");
    assert_eq!(text(&job, "jobs.0.job_state.0"), "COMPLETED");
    assert_eq!(text(&job, "meta.client.user"), me());
    assert_eq!(text(&job, "meta.plugin.type"), "openapi/slurmctld");
    let history = served.ok("GET", &format!("/slurmdb/v0.0.44/job/{id}"), "");
    assert_eq!(number(&history, "jobs.0.job_id"), id);
    let history = served.ok("GET", "/slurmdb/v0.0.44/jobs?job_name=rested&frob=1", "");
    assert_eq!(number(&history, "jobs.0.job_id"), id);
    assert!(text(&history, "warnings.0.description").contains("frob"));
    let none = served.ok("GET", "/slurmdb/v0.0.44/jobs?job_name=another", "");
    assert_eq!(at(&none, "jobs").as_array().unwrap().len(), 0);

    // A held job is released, changed and cancelled.
    let held = served.submit("held", "#!/bin/sh\nsleep 60\n", r#", "hold": true"#);
    assert_eq!(served.state(held), "PENDING");
    let path = format!("/slurm/v0.0.44/job/{held}");
    let changed = served.ok("POST", &path, r#"{"time_limit": 7, "comment": "c"}"#);
    assert_eq!(number(&changed, "results.0.job_id"), held);
    let job = served.ok("GET", &path, "");
    assert_eq!(number(&job, "jobs.0.time_limit.number"), 7);
    assert_eq!(text(&job, "jobs.0.comment"), "c");
    served.ok("POST", &path, r#"{"hold": false}"#);
    until("the job runs", || {
        (served.state(held) == "RUNNING").then_some(())
    });
    served.ok("DELETE", &path, "");
    served.site.finish(&held.to_string());
    assert_eq!(served.state(held), "CANCELLED");
    let again = served.call("DELETE", &path, "");
    assert_eq!(again.status, 409, "{again:?}");
    let unknown = served.call("DELETE", "/slurm/v0.0.44/job/4000", "");
    assert_eq!(unknown.status, 404, "{unknown:?}");
    assert_eq!(served.get("/slurm/v0.0.44/job/4000").status, 404);

    // Several at once, by name.
    let first = served.submit("many", "#!/bin/sh\nsleep 60\n", "");
    let second = served.submit("many", "#!/bin/sh\nsleep 60\n", r#", "hold": true"#);
    let body = r#"{"job_name": "many", "job_state": ["PENDING", "RUNNING"]}"#;
    served.ok("DELETE", "/slurm/v0.0.44/jobs", body);
    for id in [first, second] {
        served.site.finish(&id.to_string());
        assert_eq!(served.state(id), "CANCELLED");
    }
    let nothing = served.call("DELETE", "/slurm/v0.0.44/jobs", "{}");
    assert_eq!(nothing.status, 400, "{nothing:?}");

    // What `sbatch` refuses is refused, and files of the server are not read.
    for (more, why) in [
        (
            r#", "licenses": "matlab""#,
            "there is no license \"matlab\"",
        ),
        (r#", "required_nodes": ["/etc/hostname"]"#, "no node name"),
        (r#", "partition": "nowhere""#, "partition"),
        (r#", "time_limit": "soon""#, "time"),
    ] {
        let body = served.submission("refused", "#!/bin/sh\n", more);
        let answer = served.call("POST", "/slurm/v0.0.44/job/submit", &body);
        assert!(answer.status == 400, "{more}: {answer:?}");
        assert!(answer.error().contains(why), "{more}: {answer:?}");
    }
    let listed = served.ok("GET", "/slurm/v0.0.44/jobs", "");
    let jobs = at(&listed, "jobs").as_array().unwrap();
    assert!(jobs.iter().all(|j| text(j, "name") != "refused"));
}

#[test]
fn the_node_inventory_reports_real_license_use_and_fair_shares() {
    let server = serve_site(Site::one_node("Licenses=solver:3"), &[]);
    let license = "/slurm/v0.0.44/licenses/";
    let before = server.ok("GET", license, "");
    assert_eq!(text(&before, "licenses.0.LicenseName"), "solver");
    assert_eq!(number(&before, "licenses.0.Total"), 3);
    assert_eq!(number(&before, "licenses.0.Free"), 3);
    let job = server.submit(
        "busy",
        "#!/bin/sh\nsleep 60\n",
        r#", "licenses":"solver:2""#,
    );
    until("the license is held", || {
        (server.state(job) == "RUNNING").then_some(())
    });
    let busy = server.ok("GET", license, "");
    assert_eq!(number(&busy, "licenses.0.Used"), 2);
    assert_eq!(number(&busy, "licenses.0.Free"), 1);
    assert_eq!(number(&busy, "licenses.0.Reserved"), 0);
    server.site.text("scancel", &[&job.to_string()]);
    until("the licenses are returned", || {
        let view = server.ok("GET", license, "");
        (number(&view, "licenses.0.Free") == 3).then_some(())
    });
    let user = me();
    server
        .site
        .text("sacctmgr", &["-i", "add", "account", "lab"]);
    server.site.text(
        "sacctmgr",
        &["-i", "add", "user", &user, "account=lab", "fairshare=7"],
    );
    let path = format!("/slurm/v0.0.44/shares?accounts=lab&users={user}");
    let result = server.ok("GET", &path, "");
    assert_eq!(number(&result, "shares.total_shares"), 7);
    assert_eq!(number(&result, "shares.shares.0.shares.number"), 7);
    assert_eq!(text(&result, "shares.shares.0.name"), user);
    assert_eq!(text(&result, "shares.shares.0.parent"), "lab");
    assert_eq!(text(&result, "shares.shares.0.type.0"), "USER");
    assert_eq!(at(&result, "shares.shares").as_array().unwrap().len(), 1);
    server.site.text("purr", &["agent", "start", "test"]);
    let token = server.token(&["scope=test"]);
    assert_eq!(server.with_token(&token, "GET", &path, "").status, 403);
    assert_eq!(server.with_token("invalid", "GET", license, "").status, 401);
    let inventory = server.with_token(&token, "GET", license, "");
    assert_eq!(inventory.status, 200);
    let summary = inventory.json();
    let record = at(&summary, "licenses.0");
    assert!(record.get("user").is_none() && record.get("job").is_none());
}

#[test]
fn the_accounting_catalog_uses_live_data_and_rejects_write_methods() {
    let server = served(&[]);
    let user = me();
    let change = |args: &[&str]| server.site.text("sacctmgr", args);
    change(&[
        "-i",
        "add",
        "account",
        "lab",
        "description=science",
        "organization=research",
    ]);
    change(&["-i", "add", "user", &user, "account=lab"]);
    change(&[
        "-i",
        "add",
        "qos",
        "small",
        "priority=17",
        "maxtrespu=cpu=2",
    ]);
    change(&[
        "-i",
        "modify",
        "user",
        &user,
        "set",
        "maxjobs=3",
        "qos+=small",
    ]);
    let get = |path: &str| server.ok("GET", &format!("/slurmdb/v0.0.44/{path}"), "");
    let record = get("account/lab?with_assocs=true&with_coords=true");
    assert_eq!(text(&record, "accounts.0.description"), "science");
    assert_eq!(text(&record, "accounts.0.organization"), "research");
    assert_eq!(
        at(&record, "accounts.0.associations")
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let account = get("accounts/?organization=research");
    assert_eq!(text(&account, "accounts.0.name"), "lab");
    assert!(at(&account, "accounts.0").get("associations").is_none());
    let records = get(&format!("associations/?account=lab&user={user}&qos=small"));
    assert_eq!(
        number(&records, "associations.0.max.jobs.per.count.number"),
        3
    );
    let id = number(&records, "associations.0.id");
    let by_id = get(&format!("association/?id={id}"));
    assert_eq!(text(&by_id, "associations.0.user"), user);
    let qos = get("qos/small");
    assert_eq!(number(&qos, "qos.0.priority.number"), 17);
    assert_eq!(number(&qos, "qos.0.limits.max.tres.per.user.0.count"), 2);
    let cpu = get("tres/?type=cpu");
    assert_eq!(number(&cpu, "tres.0.id"), 1);
    assert_eq!(number(&qos, "qos.0.limits.max.tres.per.user.0.id"), 1);
    let many = get("qos/?name=normal,small");
    assert_eq!(at(&many, "qos").as_array().unwrap().len(), 2);
    change(&["-i", "modify", "qos", "small", "set", "priority=21"]);
    for version in 41..=46 {
        let path = format!("/slurmdb/v0.0.{version}/qos/small");
        assert_eq!(
            number(&server.ok("GET", &path, ""), "qos.0.priority.number"),
            21
        );
    }
    for (path, code) in [
        ("qos/absent", 404),
        ("account/missing", 404),
        ("association?id=1000000", 404),
        ("association?account=lab", 400),
        ("associations?id=a", 400),
        ("tres?typo=1", 400),
        ("accounts?with_assocs=perhaps", 400),
    ] {
        let answer = server.call("GET", &format!("/slurmdb/v0.0.44/{path}"), "");
        assert_eq!(answer.status, code, "{path}: {answer:?}");
    }
    for method in ["POST", "PUT", "PATCH"] {
        let answer = server.call(method, "/slurmdb/v0.0.44/account/lab", "");
        assert_eq!(answer.status, 405, "{method}: {answer:?}");
    }
    assert_eq!(
        text(&get("account/lab"), "accounts.0.description"),
        "science"
    );
}

#[test]
fn a_scope_token_gets_no_catalog_even_if_its_owner_is_an_operator() {
    let server = served(&[]);
    server
        .site
        .text("sacctmgr", &["-i", "add", "account", "private"]);
    server.site.text("purr", &["agent", "start", "build"]);
    let user = server.token(&[]);
    let child = server.token(&["scope=build"]);
    let path = "/slurmdb/v0.0.44/account/private";
    let data = server.with_token(&user, "GET", path, "");
    assert_eq!(data.status, 200, "{data:?}");
    assert_eq!(text(&data.json(), "accounts.0.name"), "private");
    assert_eq!(server.with_token("invalid", "GET", path, "").status, 401);
    let user_route = format!("user/{}", me());
    for route in [
        "accounts",
        "account/private",
        "account/missing",
        "associations",
        "association?id=1",
        "qos",
        "qos/normal",
        "tres",
        "clusters",
        "cluster/e2e",
        "users",
        user_route.as_str(),
        "config",
    ] {
        let path = format!("/slurmdb/v0.0.44/{route}");
        let response = server.with_token(&child, "GET", &path, "");
        assert_eq!(response.status, 403, "{route}: {response:?}");
        assert!(!response.body.contains("private"), "{response:?}");
        assert_eq!(
            response.error(),
            "a scoped token cannot read the accounting catalog"
        );
    }
    assert_eq!(
        server
            .with_token(&child, "GET", "/slurm/v0.0.44/jobs", "")
            .status,
        200
    );
}

#[test]
fn a_token_submission_applies_policy_as_the_account_user_and_keeps_its_scope() {
    let site = Site::one_node("AccountingStorageEnforce=associations,limits,qos");
    let program = site.script("site", r#"
        while IFS= read -r q; do
            case "$q" in
                *'"name":"forbidden"'*) echo '{"refuse":"site policy"}' ;;
                *'"name":"invalid"'*) echo '{"set":{"qos":"missing"}}' ;;
                *'"scope":"fix"'*) echo '{"message":"using lab","set":{"account":"lab","qos":"small"}}' ;;
                *) echo '{"refuse":"missing scope"}' ;;
            esac
        done"#);
    let config = format!("Plugin=site Program=\"/bin/sh {program}\" Hooks=submit\n");
    std::fs::write(site.path("purr.conf"), config).unwrap();
    let server = serve_site(site, &[]);
    let user = me();
    let add = |fields: &[&str]| server.site.text("sacctmgr", fields);
    add(&["-i", "add", "account", "lab"]);
    add(&["-i", "add", "user", &user, "account=lab"]);
    add(&["-i", "add", "qos", "small"]);
    add(&["-i", "modify", "user", &user, "set", "qos+=small"]);
    server.site.text("purr", &["agent", "start", "fix"]);
    let token = server.token(&["scope=fix"]);
    let submit = |name| {
        let body = server.submission(name, "#!/bin/sh\ntrue\n", r#", "hold":true"#);
        server.with_token(&token, "POST", "/slurm/v0.0.44/job/submit", &body)
    };
    let accepted = submit("inside");
    assert_eq!(accepted.status, 200, "{accepted:?}");
    assert_eq!(text(&accepted.json(), "job_submit_user_msg"), "using lab");
    let listed = server.site.text("squeue", &["-h", "-o", "%j|%a|%q"]);
    assert_eq!(listed, "inside|lab|small\n");
    let refused = submit("forbidden");
    assert_eq!(refused.status, 400, "{refused:?}");
    assert_eq!(refused.error(), "site policy");
    let bad_qos = submit("invalid");
    assert_eq!(bad_qos.status, 400, "{bad_qos:?}");
    assert!(
        bad_qos.error().to_ascii_lowercase().contains("qos"),
        "{bad_qos:?}"
    );
}

#[test]
fn who_is_not_believed_is_told_nothing_and_a_narrow_token_is_narrow() {
    let served = served(&[]);
    let token = served.token(&[]);
    let ping = "/slurm/v0.0.44/ping";
    let answer = served.with_token(&token, "GET", ping, "");
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(text(&answer.json(), "pings.0.pinged"), "UP");
    assert_eq!(text(&answer.json(), "meta.client.user"), me());
    let bearer = format!("Bearer {token}");
    let fields = [("Authorization", bearer.as_str())];
    let answer = exchange(served.tcp(), &written("GET", ping, &fields, ""));
    assert_eq!(answer.status, 200, "{answer:?}");

    // Over the network there is nothing but the token.
    let nobody = exchange(served.tcp(), &written("GET", ping, &[], ""));
    assert_eq!(nobody.status, 401, "{nobody:?}");
    let bad = served.with_token("a.b.c", "GET", ping, "");
    assert_eq!(
        (bad.status, bad.error().as_str()),
        (401, "Authentication failure")
    );
    // A body that would follow is not waited for.
    let body = served.submission("never", "#!/bin/sh\n", "");
    let request = written("POST", "/slurm/v0.0.44/job/submit", &[], &body);
    let head = &request[..request.len() - body.len()];
    let refused = exchange(served.tcp(), head);
    assert_eq!(refused.status, 401, "{refused:?}");
    assert!(refused.head.contains("Connection: close"), "{refused:?}");
    // Somebody else is not spoken for.
    let named = [("X-SLURM-USER-NAME", "root")];
    let answer = exchange(served.unix(), &written("GET", ping, &named, ""));
    assert_eq!(answer.status, 401, "{answer:?}");
    let named = [
        ("X-SLURM-USER-TOKEN", token.as_str()),
        ("X-SLURM-USER-NAME", "nobody"),
    ];
    // Whoever runs the cluster may name others, but this controller serves only that user.
    let answer = exchange(served.tcp(), &written("GET", ping, &named, ""));
    if rustix::process::geteuid().as_raw() != 0 {
        assert_eq!(answer.status, 403, "{answer:?}");
    }

    // A narrow token: its scope, and nothing else.
    served.site.text("purr", &["agent", "start", "fix"]);
    let outside = served.submit("outside", "#!/bin/sh\nsleep 60\n", r#", "hold": true"#);
    let narrow = served.token(&["scope=fix"]);
    let body = served.submission("inside", "#!/bin/sh\nsleep 60\n", r#", "hold": true"#);
    let answer = served.with_token(&narrow, "POST", "/slurm/v0.0.44/job/submit", &body);
    assert_eq!(answer.status, 200, "{answer:?}");
    let inside = number(&answer.json(), "job_id");
    let listed = served
        .with_token(&narrow, "GET", "/slurm/v0.0.44/jobs", "")
        .json();
    let jobs = at(&listed, "jobs").as_array().unwrap();
    let names: Vec<&str> = jobs.iter().map(|j| text(j, "name")).collect();
    assert_eq!(names, ["inside"]);
    let path = format!("/slurm/v0.0.44/job/{outside}");
    let answer = served.with_token(&narrow, "DELETE", &path, "");
    assert!(answer.status >= 400, "{answer:?}");
    assert_eq!(served.state(outside), "PENDING");
    let path = format!("/slurm/v0.0.44/job/{inside}");
    assert_eq!(served.with_token(&narrow, "DELETE", &path, "").status, 200);
    // It has no more rights than that: no token, no administration.
    let answer = served.with_token(&narrow, "GET", "/slurm/v0.0.44/reconfigure", "");
    assert_eq!(answer.status, 403, "{answer:?}");

    served.site.text("scancel", &[&outside.to_string()]);
}

#[test]
fn what_happens_is_streamed() {
    let served = served(&[]);
    let request = written("GET", "/events?since=0", &[], "");
    let mut reader = BufReader::new(served.unix());
    reader.get_mut().write_all(request.as_bytes()).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "HTTP/1.1 200 OK\r\n");
    let id = served.submit("watched", "#!/bin/sh\ntrue\n", "");
    // Frames end with an empty line.
    let mut next = || {
        let mut frame = Vec::new();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0, "the stream ended");
            let line = line.trim_end().to_owned();
            if line.is_empty() && !frame.is_empty() {
                return frame;
            }
            if !line.is_empty() {
                frame.push(line);
            }
        }
    };
    let finished = loop {
        let frame = next();
        if frame.iter().any(|l| l == "event: finished") {
            break frame;
        }
    };
    let data = finished
        .iter()
        .find_map(|l| l.strip_prefix("data: "))
        .unwrap();
    let data = json::parse(data.as_bytes()).unwrap();
    assert_eq!(number(&data, "job_id"), id);
    assert_eq!(text(&data, "job_state"), "COMPLETED");
    let position = finished
        .iter()
        .find_map(|l| l.strip_prefix("id: "))
        .unwrap();

    // Whoever comes back with the last id misses nothing and hears nothing twice.
    let fields = [("Last-Event-ID", position)];
    let request = written("GET", "/events?since=0", &fields, "");
    let mut again = BufReader::new(served.unix());
    again.get_mut().write_all(request.as_bytes()).unwrap();
    let other = served.submit("later", "#!/bin/sh\ntrue\n", "");
    let mut seen = String::new();
    while !seen.contains("event: finished") {
        assert!(again.read_line(&mut seen).unwrap() > 0, "the stream ended");
    }
    assert!(seen.contains(&format!("\"job_id\":{other}")), "{seen}");
    assert!(!seen.contains(&format!("\"job_id\":{id},")), "{seen}");
}

#[test]
fn the_cluster_is_described_and_reserved_over_http() {
    let served = served(&[]);
    let host = common::hostname();
    for (path, check) in [
        ("/slurm/v0.0.44/nodes", "nodes.0.name"),
        ("/slurm/v0.0.44/partitions", "partitions.0.name"),
        ("/slurm/v0.0.44/reservations", "reservations"),
        ("/slurm/v0.0.44/diag", "statistics.jobs_submitted"),
        ("/slurm/v0.0.44/licenses", "licenses"),
        ("/slurm/v0.0.44/shares", "shares.shares"),
        ("/slurm/v0.0.41/partition/main/", "partitions.0.name"),
    ] {
        at(&served.ok("GET", path, ""), check);
    }
    let node = served.ok("GET", &format!("/slurm/v0.0.44/node/{host}"), "");
    assert_eq!(text(&node, "nodes.0.name"), host);
    assert_eq!(served.get("/slurm/v0.0.44/node/nope").status, 404);
    assert_eq!(served.get("/slurm/v0.0.44/partition/nope").status, 404);
    assert_eq!(served.get("/slurm/v0.0.44/reservation/nope").status, 404);

    let body = format!(
        r#"{{"name": "shut", "node_list": ["{host}"], "users": ["{}"],
            "start_time": {{"number": 4000000000, "set": true}}, "duration": 60}}"#,
        me()
    );
    let made = served.ok("POST", "/slurm/v0.0.44/reservation", &body);
    assert_eq!(text(&made, "reservations.0.name"), "shut");
    let body = r#"{"name": "shut", "duration": 90}"#;
    let made = served.ok("POST", "/slurm/v0.0.44/reservation", body);
    assert_eq!(
        number(&made, "reservations.0.end_time.number"),
        4_000_000_000 + 90 * 60
    );
    served.ok("DELETE", "/slurm/v0.0.44/reservation/shut", "");
    let left = served.ok("GET", "/slurm/v0.0.44/reservations", "");
    assert_eq!(at(&left, "reservations").as_array().unwrap().len(), 0);

    // Only who may: the test user runs the cluster and is its operator.
    let path = format!("/slurm/v0.0.44/node/{host}");
    let drain = r#"{"state": ["DRAIN"]}"#;
    assert_eq!(served.call("POST", &path, drain).status, 400);
    served.ok("POST", &path, r#"{"state": ["DRAIN"], "reason": "test"}"#);
    let node = served.ok("GET", &path, "");
    assert!(format!("{node:?}").contains("DRAIN"));
    served.ok("POST", &path, r#"{"state": ["RESUME"]}"#);
    served.ok("GET", "/slurm/v0.0.44/reconfigure", "");
    served.ok("POST", "/slurm/v0.0.44/reconfigure", "");
}

#[test]
fn topology_reconfigure_and_partition_state_work_over_http() {
    let host = common::hostname();
    let site = Site::one_node("TopologyPlugin=topology/tree");
    std::fs::write(
        site.path("topology.conf"),
        format!("SwitchName=s0 Nodes={host}\n"),
    )
    .unwrap();
    let server = serve_site(site, &[]);

    // Topology reports configured tree switches.
    let topo = server.ok("GET", "/slurm/v0.0.44/topology", "");
    assert_eq!(text(&topo, "topology.0.SwitchName"), "s0");
    assert_eq!(number(&topo, "topology.0.Level"), 0);
    assert_eq!(text(&topo, "topology.0.Nodes.0"), host);

    // Reconfigure accepts both GET and POST; PUT reports both.
    server.ok("POST", "/slurm/v0.0.44/reconfigure", "");
    server.ok("POST", "/slurm/v0.0.44/reconfigure", "{}");
    let put_reconf = server.call("PUT", "/slurm/v0.0.44/reconfigure", "");
    assert_eq!(put_reconf.status, 405, "{put_reconf:?}");
    assert!(
        put_reconf.head.contains("Allow: GET, POST"),
        "{put_reconf:?}"
    );

    // Partition state transitions, validation, wildcard refusal, and scoped-token denial.
    let part = "/slurm/v0.0.44/partition/main";
    for state in ["DRAIN", "DOWN", "INACTIVE", "UP"] {
        let body = format!(r#"{{"state":["{state}"]}}"#);
        server.ok("POST", part, &body);
        let got = server.ok("GET", part, "");
        assert_eq!(text(&got, "partitions.0.partition.state.0"), state);
    }
    for (path, body) in [
        ("/slurm/v0.0.44/partition/ma*", r#"{"state":["DRAIN"]}"#),
        (part, "{}"),
        (part, r#"{"state":["BOGUS"]}"#),
        (part, r#"{"state":["UP","DOWN"]}"#),
        (part, r#"{"max_time":10}"#),
    ] {
        let bad = server.call("POST", path, body);
        assert_eq!(bad.status, 400, "{path} {body}: {bad:?}");
    }
    let put_part = server.call("PUT", part, "");
    assert_eq!(put_part.status, 405, "{put_part:?}");
    assert!(put_part.head.contains("Allow: GET, POST"), "{put_part:?}");

    server.site.text("purr", &["agent", "start", "ops"]);
    let narrow = server.token(&["scope=ops"]);
    assert_eq!(
        server
            .with_token(&narrow, "POST", "/slurm/v0.0.44/reconfigure", "")
            .status,
        403
    );
    assert_eq!(
        server
            .with_token(&narrow, "POST", part, r#"{"state":["DRAIN"]}"#)
            .status,
        403
    );
}

#[test]
fn extended_job_updates_catalog_and_openapi_work_over_http() {
    let host = common::hostname();
    let server = serve_site(Site::one_node("Licenses=solver:3"), &[]);
    let user = me();

    // Extended job updates backed by JobChange.
    let held = server.submit(
        "upd",
        "#!/bin/sh\nsleep 60\n",
        r#", "hold":true, "time_limit":20"#,
    );
    let job_path = format!("/slurm/v0.0.44/job/{held}");
    server.ok("POST", &job_path, r#"{"time_limit":"+15"}"#);
    assert_eq!(
        number(&server.ok("GET", &job_path, ""), "jobs.0.time_limit.number"),
        35
    );
    server.ok("POST", &job_path, r#"{"time_limit":"-5"}"#);
    assert_eq!(
        number(&server.ok("GET", &job_path, ""), "jobs.0.time_limit.number"),
        30
    );
    let now_secs = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let deadline = now_secs + 7200;
    server.ok(
        "POST",
        &job_path,
        &format!(r#"{{"deadline":{deadline},"licenses":"solver:2","switches":"1@10:00"}}"#),
    );
    let view = server.ok("GET", &job_path, "");
    assert_eq!(number(&view, "jobs.0.deadline.number"), deadline);
    assert_eq!(text(&view, "jobs.0.licenses"), "solver:2");
    server.ok(
        "POST",
        &job_path,
        r#"{"deadline":0,"licenses":"","switches":0}"#,
    );
    let cleared = server.ok("GET", &job_path, "");
    assert_eq!(number(&cleared, "jobs.0.deadline.number"), 0);
    assert_eq!(text(&cleared, "jobs.0.licenses"), "");
    for bad in [
        r#"{"core_specification":-1}"#,
        r#"{"thread_specification":-1}"#,
        r#"{"switches":"bad"}"#,
    ] {
        assert_eq!(server.call("POST", &job_path, bad).status, 400, "{bad}");
    }
    server.ok("DELETE", &job_path, "");

    let array = server.submit(
        "arr",
        "#!/bin/sh\nsleep 60\n",
        r#", "hold":true, "array":"1-3""#,
    );
    let arr_path = format!("/slurm/v0.0.44/job/{array}");
    server.ok("POST", &arr_path, r#"{"array_task_throttle":2}"#);
    assert_eq!(
        number(
            &server.ok("GET", &arr_path, ""),
            "jobs.0.array_max_tasks.number"
        ),
        2
    );
    server.ok("POST", &arr_path, r#"{"array_task_throttle":0}"#);
    assert_eq!(
        number(
            &server.ok("GET", &arr_path, ""),
            "jobs.0.array_max_tasks.number"
        ),
        0
    );
    server.ok("DELETE", &arr_path, "");

    // Read-only slurmdb clusters, users, and config endpoints.
    server
        .site
        .text("sacctmgr", &["-i", "add", "account", "lab"]);
    server
        .site
        .text("sacctmgr", &["-i", "add", "user", &user, "account=lab"]);
    let clusters = server.ok("GET", "/slurmdb/v0.0.44/clusters?with_assocs=true", "");
    assert_eq!(text(&clusters, "clusters.0.name"), "e2e");
    assert_eq!(text(&clusters, "clusters.0.nodes"), host);
    assert_eq!(number(&clusters, "clusters.0.node_count"), 1);
    assert_eq!(text(&clusters, "clusters.0.tres.list.0.type"), "cpu");
    assert!(
        at(&clusters, "clusters.0.associations")
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    let one_cluster = server.ok("GET", "/slurmdb/v0.0.44/cluster/e2e", "");
    assert_eq!(text(&one_cluster, "clusters.0.name"), "e2e");
    assert_eq!(server.get("/slurmdb/v0.0.44/cluster/missing").status, 404);

    let users = server.ok(
        "GET",
        &format!("/slurmdb/v0.0.44/users?name={user}&with_assocs=true&with_coords=true"),
        "",
    );
    assert_eq!(text(&users, "users.0.name"), user);
    assert!(
        at(&users, "users.0.associations")
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    let one_user = server.ok("GET", &format!("/slurmdb/v0.0.44/user/{user}"), "");
    assert_eq!(text(&one_user, "users.0.name"), user);
    assert_eq!(server.get("/slurmdb/v0.0.44/user/missing").status, 404);

    let config = server.ok("GET", "/slurmdb/v0.0.44/config", "");
    for key in [
        "clusters",
        "tres",
        "accounts",
        "users",
        "qos",
        "associations",
    ] {
        assert!(at(&config, key).as_array().is_some(), "{key}");
    }
    assert_eq!(server.get("/slurmdb/v0.0.44/config?typo=1").status, 400);
    for version in 41..=46 {
        let path = format!("/slurmdb/v0.0.{version}/config");
        assert_eq!(text(&server.ok("GET", &path, ""), "clusters.0.name"), "e2e");
    }
    for path in ["clusters", "cluster/e2e", "tres", "config"] {
        for method in ["POST", "DELETE", "PATCH"] {
            let answer = server.call(method, &format!("/slurmdb/v0.0.44/{path}"), "");
            assert_eq!(answer.status, 405, "{method} {path}: {answer:?}");
        }
    }
    for (path, methods) in [
        ("users", &["DELETE", "PUT", "PATCH"][..]),
        (&format!("user/{user}"), &["POST", "PUT", "PATCH"][..]),
    ] {
        for method in methods {
            let answer = server.call(method, &format!("/slurmdb/v0.0.44/{path}"), "");
            assert_eq!(answer.status, 405, "{method} {path}: {answer:?}");
        }
    }

    // OpenAPI advertises the added paths and reservation schema fields.
    let spec = server.ok("GET", "/openapi/v3", "");
    let paths = at(&spec, "paths");
    assert!(
        paths
            .get("/slurm/v0.0.44/topology")
            .and_then(|v| v.get("get"))
            .is_some()
    );
    assert!(
        paths
            .get("/slurm/v0.0.44/reconfigure")
            .and_then(|v| v.get("post"))
            .is_some()
    );
    assert!(
        paths
            .get("/slurm/v0.0.44/partition/{partition_name}")
            .and_then(|v| v.get("post"))
            .is_some()
    );
    for path in [
        "/slurmdb/v0.0.44/clusters",
        "/slurmdb/v0.0.44/cluster/{cluster_name}",
        "/slurmdb/v0.0.44/users",
        "/slurmdb/v0.0.44/user/{user_name}",
        "/slurmdb/v0.0.44/config",
    ] {
        assert!(
            paths.get(path).and_then(|v| v.get("get")).is_some(),
            "{path}"
        );
    }
    let res_props = at(&spec, "components.schemas")
        .get("v0.0.44_reservation_desc_msg")
        .and_then(|v| v.get("properties"))
        .unwrap();
    for field in [
        "accounts",
        "burst_buffer",
        "comment",
        "core_count",
        "features",
        "licenses",
        "max_start_delay",
        "tres",
    ] {
        assert!(res_props.get(field).is_some(), "{field}");
    }
}

#[test]
fn what_is_not_there_and_health_are_answered() {
    let served = served(&[]);
    for (path, said) in [
        ("/healthz", "HEALTHY"),
        ("/livez", "LIVE"),
        ("/readyz", "READY"),
    ] {
        let answer = exchange(served.tcp(), &written("GET", path, &[], ""));
        assert_eq!((answer.status, answer.body.as_str()), (200, said), "{path}");
    }
    let answer = served.get("/openapi/v3");
    assert_eq!(answer.status, 200);
    assert!(answer.body.contains("slurm_v0044_post_job_submit"));
    assert_eq!(served.get("/slurm/v0.0.44/frobs").status, 404);
    assert_eq!(served.get("/slurm/v0.0.1/ping").status, 404);
    let answer = served.call("PUT", "/slurm/v0.0.44/ping", "");
    assert_eq!(answer.status, 405, "{answer:?}");
    assert!(answer.head.contains("Allow: GET"), "{answer:?}");
    let answer = served.call("POST", "/slurm/v0.0.44/job/submit", "{not json");
    assert_eq!(answer.status, 400, "{answer:?}");
    // Several requests on one connection, the last without keeping it.
    let mut reader = BufReader::new(served.unix());
    let first = written("GET", "/livez", &[], "");
    let last = written("GET", "/healthz", &[("Connection", "close")], "");
    reader
        .get_mut()
        .write_all((first + &last).as_bytes())
        .unwrap();
    assert_eq!(read_answer(&mut reader).body, "LIVE");
    assert_eq!(read_answer(&mut reader).body, "HEALTHY");
    let mut rest = Vec::new();
    assert_eq!(reader.read_to_end(&mut rest).unwrap(), 0);
}

#[test]
fn slow_and_greedy_clients_do_not_hold_up_others() {
    // Each source may have half of 32 connections.
    let served = served(&["--max-connections", "32"]);
    let ping = written("GET", "/slurm/v0.0.44/ping", &[], "");
    // Some say nothing, some half a request, some half a body.
    let mut held = Vec::new();
    for start in [
        "",
        "GET /slurm/v0.0.44/ping HTT",
        "POST /slurm/v0.0.44/job/submit HTTP/1.1\r\nContent-Length: 9000\r\n\r\n{",
    ] {
        for _ in 0..2 {
            let mut stream = served.unix();
            stream.write_all(start.as_bytes()).unwrap();
            held.push(stream);
        }
    }
    let started = Instant::now();
    for _ in 0..20 {
        assert_eq!(exchange(served.unix(), &ping).status, 200);
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // Beyond its share of sixteen a source is turned away, and others are not.
    for _ in 0..10 {
        held.push(served.unix());
    }
    // Admission can send 503 and close before the client writes, including
    // while the server is still processing the held connections' EOFs.
    let probe = || {
        let mut reader = BufReader::new(served.unix());
        let sent = reader.get_mut().write_all(ping.as_bytes());
        let status = read_answer(&mut reader).status;
        if let Err(error) = sent {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(status, 503);
        }
        assert!(matches!(status, 200 | 503), "unexpected HTTP {status}");
        status
    };
    until("the source is full", || (probe() == 503).then_some(()));
    let token = served.token(&[]);
    let answer = served.with_token(&token, "GET", "/slurm/v0.0.44/ping", "");
    assert_eq!(answer.status, 200, "{answer:?}");
    drop(held);
    until("there is room again", || (probe() == 200).then_some(()));
}

#[test]
fn what_one_source_sends_at_once_is_bounded() {
    let served = served(&[]);
    // Four bodies of the longest there may be are all that one source gets to hold.
    let head = "POST /slurm/v0.0.44/job/submit HTTP/1.1\r\nContent-Length: 16777216\r\n\
                Expect: 100-continue\r\n\r\n";
    let held: Vec<BufReader<UnixStream>> = (0..4)
        .map(|_| {
            let mut stream = BufReader::new(served.unix());
            stream.get_mut().write_all(head.as_bytes()).unwrap();
            // It is told to go on once there is room for what it announced.
            let mut said = String::new();
            stream.read_line(&mut said).unwrap();
            assert_eq!(said, "HTTP/1.1 100 Continue\r\n");
            stream
        })
        .collect();
    let submit = || served.call("POST", "/slurm/v0.0.44/job/submit", "{}");
    assert_eq!(submit().status, 503);
    let token = served.token(&[]);
    let answer = served.with_token(&token, "POST", "/slurm/v0.0.44/job/submit", "{}");
    assert_eq!(answer.status, 400, "{answer:?}");
    drop(held);
    until("there is room again", || {
        (submit().status == 400).then_some(())
    });
}

#[test]
fn one_request_on_standard_input_is_served() {
    let served = served(&[]);
    let mut command = std::process::Command::new(served.site.path("a/run/bin/slurmrestd"));
    command
        .env_clear()
        .env("PURR_RUN_DIR", served.site.path("a/run"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let request = written("GET", "/slurm/v0.0.44/ping", &[], "");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    let output = Site::finished(child, "slurmrestd");
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(said.starts_with("HTTP/1.1 200 OK\r\n"), "{said}");
    assert!(said.contains("\"pinged\": \"UP\""), "{said}");
}

#[test]
fn node_names_are_counted_before_they_are_written_out() {
    let mut served = served(&[]);
    // Each group of brackets can cost a frame of the stack.
    let deep = format!("/slurm/v0.0.44/node/n{}", "[1]".repeat(4000));
    assert_eq!(served.get(&deep).status, 400);
    assert!(served.server.try_wait().unwrap().is_none());

    // A few bytes can stand for millions of names.
    let pid = served.server.id();
    let peak = || {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let line = status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .unwrap();
        line.split_whitespace()
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let before = peak();
    let words = [r#""n[1-1000000]""#; 16].join(",");
    let many = [
        (
            "POST",
            "nodes",
            format!(r#"{{"name": [{words}], "state": ["RESUME"]}}"#),
        ),
        ("DELETE", "jobs", format!(r#"{{"nodes": [{words}]}}"#)),
        (
            "POST",
            "reservation",
            format!(r#"{{"name": "r", "node_list": [{words}]}}"#),
        ),
        (
            "POST",
            "job/submit",
            format!(r##"{{"script": "#!/bin/sh\n", "job": {{"required_nodes": [{words}]}}}}"##),
        ),
    ];
    for (method, path, body) in many {
        let answer = served.call(method, &format!("/slurm/v0.0.44/{path}"), &body);
        assert_eq!(answer.status, 400, "{path}: {answer:?}");
        assert!(answer.error().contains("nodes"), "{path}: {answer:?}");
    }
    let answer = served.get("/slurmdb/v0.0.44/jobs?node=n[1-1000000]");
    assert_eq!(answer.status, 400, "{answer:?}");
    let grown = (peak() - before) >> 10;
    assert!(grown < 64, "{grown} MB more");
}

#[test]
fn a_large_request_takes_no_longer_than_it_is_long() {
    let served = served(&[]);
    let environment: Vec<String> = (0..100_000).map(|i| format!("\"V{i:07}=\"")).collect();
    let body = format!(
        r##"{{"script": "#!/bin/sh\n", "job": {{"environment": [{}],
            "current_working_directory": "/tmp", "hold": true}}}}"##,
        environment.join(",")
    );
    let started = Instant::now();
    assert_eq!(
        served
            .call("POST", "/slurm/v0.0.44/job/submit", &body)
            .status,
        200
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );

    // A name given twice in a body counts once, the last time, and is looked at once.
    let body = format!(
        r##"{{"script": "#!/bin/sh\n", "job": {{"user_id": "0", "user_id": "{}",
            "environment": ["A=b"], "current_working_directory": "/tmp", "hold": true}}}}"##,
        me()
    );
    served.ok("POST", "/slurm/v0.0.44/job/submit", &body);
}

#[test]
fn a_field_that_says_two_things_or_nothing_is_refused() {
    let served = served(&[]);
    let token = served.token(&[]);
    let (name, token) = (me(), token.as_str());
    let bearer = format!("Bearer {token}");
    let ask = |fields: &[(&str, &str)]| {
        let request = written("GET", "/slurm/v0.0.44/ping", fields, "");
        exchange(served.tcp(), &request).status
    };
    let user = "X-SLURM-USER-NAME";
    let shown = "X-SLURM-USER-TOKEN";
    assert_eq!(ask(&[(shown, token), (user, &name)]), 200);
    for fields in [
        [(shown, token), (user, name.as_str()), (user, "root")].as_slice(),
        &[(shown, token), (user, "root"), (user, &name)],
        &[(shown, token), (user, "")],
        &[(shown, token), (shown, token)],
        &[(shown, "")],
        &[(shown, token), ("Authorization", &bearer)],
        &[("Authorization", &bearer), ("Authorization", &bearer)],
        &[("Authorization", "Bearer")],
    ] {
        assert_eq!(ask(fields), 400, "{fields:?}");
    }
    // Nor does the kernel's word stand in for an empty one.
    let empty = [(shown, "")];
    let request = written("GET", "/slurm/v0.0.44/ping", &empty, "");
    assert_eq!(exchange(served.unix(), &request).status, 400);
}

#[test]
fn a_refused_token_is_logged_with_where_it_came_from() {
    let mut served = served(&[]);
    let answer = served.with_token("a.b.c", "GET", "/slurm/v0.0.44/ping", "");
    assert_eq!(answer.status, 401, "{answer:?}");
    served.server.kill().unwrap();
    let mut said = String::new();
    let mut stderr = served.server.stderr.take().unwrap();
    stderr.read_to_string(&mut said).unwrap();
    assert!(said.contains("refused a token from 127.0.0.1"), "{said}");
}

#[test]
fn the_stream_of_a_token_ends_with_its_key() {
    let served = served(&[]);
    let token = served.token(&["lifespan=600"]);
    let fields = [("X-SLURM-USER-TOKEN", token.as_str())];
    let mut stream = served.tcp();
    let request = written("GET", "/events", &fields, "");
    stream.write_all(request.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "HTTP/1.1 200 OK\r\n");

    let key = served.site.path("jwt.key");
    std::fs::remove_file(&key).unwrap();
    let mut file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key)
        .unwrap();
    file.write_all(&[8; 32]).unwrap();
    served.site.text("scontrol", &["reconfigure"]);
    // Something comes at least every fifteen seconds while the stream goes on.
    let started = Instant::now();
    while reader.read_line(&mut line).unwrap() > 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "it goes on");
    }
}

#[test]
fn a_key_that_is_not_there_leaves_tokens_off_and_is_said() {
    let jwks = "AuthAltTypes=auth/jwt\nAuthAltParameters=jwks=/nonexistent/jwks.json\n";
    let mut site = Site::one_node(jwks);
    site.start("daemon", "a", &[]);
    let refused = site.run_on("a", "scontrol", &["token"]);
    assert!(!refused.status.success(), "{refused:?}");
    let log = std::fs::read_to_string(site.path("a/daemon.log")).unwrap();
    assert!(log.contains("tokens are not used"), "{log}");
}

#[test]
fn the_server_takes_the_descriptors_it_may() {
    // Lowered for who is started from here, which the server raises again.
    let limit = getrlimit(Resource::Nofile);
    let lowered = Rlimit {
        current: Some(1024),
        ..limit
    };
    setrlimit(Resource::Nofile, lowered).unwrap();
    let served = served(&[]);
    let limits = std::fs::read_to_string(format!("/proc/{}/limits", served.server.id())).unwrap();
    let line = limits
        .lines()
        .find_map(|l| l.strip_prefix("Max open files"));
    let soft = line.unwrap().split_whitespace().next().unwrap();
    let most = limit.maximum.unwrap_or(u64::MAX).min(65_536);
    assert!(soft.parse::<u64>().unwrap() >= most, "{soft} of {most}");
}
