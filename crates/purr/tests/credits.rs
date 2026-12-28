//! Credit quotes and competing admissions over the real daemon's socket.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use common::{Site, until};
use purr_net::json::{self, Value};
use rustix::process::Signal;

fn site(allowance: u64) -> Site {
    let site = Site::one_node("");
    let conf =
        format!("Credits={allowance} CpuRate=4 GpuRate=24 CheapHoursUTC=1-6 CheapPercent=50\n");
    std::fs::write(site.path("purr.conf"), conf).unwrap();
    site
}

fn online(site: &Site) {
    until("node online", || {
        let result = site.run("sinfo", &["-h", "-o", "%T"]);
        (result.status.success() && result.stdout == b"idle\n").then_some(())
    });
}

fn quote(site: &Site) -> Value {
    let args = ["--quote", "--json", "--spot", "--time=1", "--wrap=true"];
    let text = site.text("sbatch", &args);
    let doc = json::parse(text.as_bytes()).unwrap();
    assert!(
        doc.get("start").is_some() && doc.get("wait_s").is_some(),
        "{text}"
    );
    doc.get("credits").unwrap().clone()
}

fn number(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap()
}

#[test]
fn simultaneous_clients_get_one_hold_and_a_restart_does_not_duplicate_it() {
    let mut site = site(120);
    let daemon = site.start("daemon", "a", &[]);
    online(&site);
    for _ in 0..2 {
        let terms = quote(&site);
        assert_eq!(number(&terms, "rate_per_second"), 2);
        assert_eq!(number(&terms, "reservation"), 120);
        assert_eq!(number(&terms, "available"), 120);
    }
    assert_eq!(site.text("squeue", &["-h"]), "");
    let args = [
        "--hold",
        "--parsable",
        "--spot",
        "--time=1",
        "--max-credits=120",
        "--wrap=true",
    ];
    let clients = (0..4)
        .map(|_| site.spawn_on("a", "sbatch", &args))
        .collect::<Vec<_>>();
    let mut accepted = Vec::new();
    for client in clients {
        let result = Site::finished(client, "sbatch");
        if result.status.success() {
            accepted.push(String::from_utf8(result.stdout).unwrap());
        } else {
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("Insufficient scheduling credits"),
                "{result:?}"
            );
        }
    }
    assert_eq!(accepted, ["1\n"]);
    site.signal(daemon, Signal::KILL);
    site.reap(daemon);
    site.start("daemon", "a", &[]);
    online(&site);
    let blocked = site.run(
        "sbatch",
        &["--quote", "--json", "--spot", "-t1", "--wrap=true"],
    );
    assert!(!blocked.status.success(), "{blocked:?}");
    let doc = json::parse(&blocked.stdout).unwrap();
    assert_eq!(
        doc.get("error").unwrap().get("code").unwrap().as_str(),
        Some("INSUFFICIENT_CREDITS")
    );
    site.text("scancel", &["1"]);
    assert_eq!(number(&quote(&site), "available"), 120);
    assert_eq!(site.text("sbatch", &args), "2\n");
}

#[test]
fn history_reports_the_refund_and_the_available_balance_agrees() {
    let mut site = site(2400);
    site.start("daemon", "a", &[]);
    online(&site);
    let id = site.text("sbatch", &["--parsable", "-t1", "--wrap=sleep 0.1"]);
    site.finish(id.trim());
    let history = site.text("sacct", &["-X", "--json", "-j", id.trim()]);
    let doc = json::parse(history.as_bytes()).unwrap();
    let job = &doc.get("jobs").unwrap().as_array().unwrap()[0];
    let terms = job.get("credits").unwrap();
    let debit = number(terms, "spent");
    assert!(debit > 0);
    assert_eq!(
        debit + number(terms, "refund"),
        number(terms, "reservation")
    );
    assert_eq!(number(&quote(&site), "available"), 2400 - debit);
}
