//! One real service and guest. A controlled meter supplies GPU readings
//! for their live process IDs. No device or driver is required.

use crate::harness::{Cluster, Plan, can_run, reserve_port};
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

fn readings(c: &Cluster, service: u32, guest: u32, mb: u32, busy: u8) {
    let guests = if guest == 0 { 0 } else { 100 };
    let mut data = format!(
        "gpu /dev/null memory 1000 used {} busy {busy} temp 40 clock 2100\n",
        mb + guests
    );
    if service != 0 {
        writeln!(data, "use /dev/null pid {service} used {mb} busy {busy}").unwrap();
    }
    if guest != 0 {
        writeln!(data, "use /dev/null pid {guest} used 100 busy 30").unwrap();
    }
    std::fs::write(c.path("meter.next"), data).unwrap();
    std::fs::rename(c.path("meter.next"), c.path("meter.state")).unwrap();
}

fn exchange(c: &Cluster, start: usize) {
    let mut times = Vec::new();
    for i in start..start + 64 {
        let now = Instant::now();
        std::fs::write(c.path("next"), format!("{i}\n")).unwrap();
        std::fs::rename(c.path("next"), c.path("request")).unwrap();
        let expected = format!("{}\n", i + 1);
        while c.read("response") != expected {
            assert!(
                now.elapsed() < Duration::from_secs(3),
                "service stopped at {i}"
            );
            std::thread::sleep(Duration::from_micros(200));
        }
        times.push(now.elapsed().as_micros());
    }
    times.sort_unstable();
    println!(
        "service first={start} n=64 p50_us={} p95_us={} max_us={}",
        times[31], times[59], times[63]
    );
}

#[test]
fn a_service_reclaims_idle_shares_while_the_guest_saves_and_resumes() {
    if !can_run() {
        return;
    }
    let c=Cluster::prepared(Plan {
        conf:"GresTypes=gpu,shard\nNodeName=DEFAULT Gres=gpu:1,shard:10\nPartitionName=spare Nodes=ALL\n".into(),
        ..Plan::default()
    },reserve_port());
    std::fs::write(
        c.path("gres.conf"),
        "Name=gpu File=/dev/null\nName=shard Count=10 File=/dev/null\n",
    )
    .unwrap();
    let meter = c.path("meter");
    std::fs::write(
        &meter,
        r#"#!/bin/sh
[ "$1" = --describe ] && exit 0
while :; do cat "$0.state"; echo end; sleep 0.1; done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&meter, std::fs::Permissions::from_mode(0o755)).unwrap();
    readings(&c, 0, 0, 0, 0);
    std::fs::write(c.path("purr.conf"),format!(
        "GpuMeter={}\nEnforceShards=yes\nLendAfter=1s\nSpareMargin=100M\nPartition=main Lend=yes\nPartition=spare Spare=yes GraceTime=5\n",meter.display())).unwrap();
    let c = c.started();
    let service = r#"
echo $$ > owner
last=0
while :; do
    if test -s request && read -r i <request && test "$last" != "$i"; then
        echo $((i + 1)) > response
        last=$i
    fi
    sleep 0.002
done"#;
    let id = c
        .run(
            "purr",
            &[
                "service",
                "start",
                "-p",
                "main",
                "--mem=128M",
                "--gres=shard:9",
                "--",
                "sh",
                "-c",
                service,
            ],
        )
        .ok();
    c.wait("owner is serving", |c| {
        c.read("owner").trim().parse::<u32>().is_ok()
    });
    let owner = c.read("owner").trim().parse().unwrap();
    readings(&c, owner, 0, 100, 0);
    exchange(&c, 1);
    let guest = c.sbatch(
        &[
            "-p",
            "spare",
            "--gres=shard:4",
            "--mem=128M",
            "--save-and-yield",
            "--requeue",
            "-o",
            "guest.log",
        ],
        r#"
set -e
if [ -n "$PURR_RESUME_FROM" ]; then
    test "$PURR_RESUME_FROM" = snapshot && test "$(cat snapshot)" = saved || exit 9
    echo "$SLURM_RESTART_COUNT" > restored
    exit 0
fi
trap 'echo saved > snapshot; purr checkpoint snapshot; touch acknowledged; exit 0' TERM
echo $$ > borrower
while :; do echo x >> ticks; sleep 0.02; done"#,
    );
    // A card with a preexisting owner may first need ten quiet seconds.
    let begin = Instant::now();
    while c.read("borrower").trim().parse::<u32>().is_err()
        && begin.elapsed() < Duration::from_secs(12)
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    c.wait("guest received borrowed units", |c| {
        c.read("borrower").trim().parse::<u32>().is_ok()
    });
    let borrower = c.read("borrower").trim().parse().unwrap();
    readings(&c, owner, borrower, 100, 0);
    exchange(&c, 101);
    assert!(c.read("ticks").len() > 4);
    let loud = Instant::now();
    readings(&c, owner, borrower, 100, 90);
    c.wait("controller observed a freeze", |c| {
        let view = c.run("purr", &["status", &guest.to_string()]).ok();
        view.replace(' ', "").contains("\"guest_frozen\":true")
    });
    println!("controller_freeze_ms={}", loud.elapsed().as_millis());
    let frozen = c.read("ticks");
    exchange(&c, 201);
    assert_eq!(frozen, c.read("ticks"));
    let pressure = Instant::now();
    readings(&c, owner, borrower, 880, 90);
    exchange(&c, 301);
    c.wait("checkpoint was accepted", |c| {
        c.path("acknowledged").exists()
    });
    c.wait_state(guest, &["PENDING"]);
    println!(
        "guest_checkpoint_and_exit_upper_ms={}",
        pressure.elapsed().as_millis()
    );
    assert_eq!(c.read("owner").trim(), owner.to_string());
    assert_eq!(c.shown(guest, "Restarts"), "1");
    readings(&c, 0, 0, 0, 0);
    c.run("purr", &["service", "stop", id.trim()]).ok();
    c.wait("guest restarted after service stopped", |c| {
        c.read("restored").trim() == "1"
    });
    c.wait_state(guest, &["COMPLETED"]);
}

#[test]
fn ninety_six_share_owners_enforce_the_exact_floor_after_reconnect() {
    if !can_run() {
        return;
    }
    // The missing MiB makes round-to-nearest grant one MiB too much.
    let c = Cluster::prepared(
        Plan {
            conf: "GresTypes=gpu,shard\nNodeName=DEFAULT Gres=gpu:1,shard:96\n".into(),
            ..Plan::default()
        },
        reserve_port(),
    );
    std::fs::write(
        c.path("gres.conf"),
        "Name=gpu File=/dev/null\nName=shard Count=96 File=/dev/null\n",
    )
    .unwrap();
    let path = c.path("counter");
    std::fs::write(
        &path,
        r#"#!/bin/sh
[ "$1" = --describe ] && exit 0
while :; do cat "$0.state"; echo end; sleep 0.1; done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        c.path("purr.conf"),
        format!("GpuMeter={}\nEnforceShards=yes\n", path.display()),
    )
    .unwrap();
    let publish = |c: &Cluster, lines: &str, total: u32| {
        let sample = format!("gpu /dev/null memory 98303 used {total} busy 20 temp 40\n{lines}");
        std::fs::write(c.path("next"), sample).unwrap();
        std::fs::rename(c.path("next"), c.path("counter.state")).unwrap();
    };
    publish(&c, "", 0);
    let c = c.started();
    let run = |name: &str| {
        let id = c.sbatch(
            &["--no-requeue", "--mem=128M", "--gres=shard:4", "-o", name],
            &format!("echo $$ > {name}.pid; while ! test -f finish; do sleep .05; done"),
        );
        let file = format!("{name}.pid");
        c.wait("live metered process", |c| {
            c.read(&file).trim().parse::<u32>().is_ok()
        });
        (id, c.read(&file).trim().to_owned())
    };
    let (owner, a) = run("owner");
    let (neighbor, b) = run("neighbor");
    let sample = |used: u32| {
        publish(
            &c,
            &format!(
                "use /dev/null pid {a} used {used} busy 10\nuse /dev/null pid {b} used 3000 busy 10\n"
            ),
            used + 3000,
        );
    };
    let at_limit = |c: &Cluster| {
        let text = c.run("purr", &["gpus", "--json"]).out.replace(' ', "");
        text.contains("\"uses_mb\":4095")
            && text.contains("\"uses_mb\":3000")
            && text.matches("\"holds_mb\":4095").count() == 2
    };
    sample(4095);
    c.wait("both owners at or below the floor", at_limit);
    c.controller.as_ref().unwrap().restart();
    c.wait("meter and ownership restored", at_limit);
    sample(4096);
    c.wait_state(owner, &["OUT_OF_MEMORY"]);
    assert_eq!(
        c.shown(owner, "Reason"),
        "used_4096_MB_of_memory_on_GPU_0,_but_4_of_its_96_shards_allow_4095_MB"
    );
    assert_eq!(c.sacct(owner, "ExitCode"), "0:125");
    assert_eq!(c.shown(owner, "Restarts"), "0");
    assert!(c.read("owner").contains("4 of its 96 shards allow 4095 MB"));
    assert_eq!(c.shown(neighbor, "JobState"), "RUNNING");
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(neighbor, &["COMPLETED"]);
    assert_eq!(c.sacct(neighbor, "GPUMemMaxMiB"), "3000");
}

/// Exercise the sampled per-owner limit independently from the lending
/// test. Run only on a reserved single-card host with a real CUDA driver.
#[test]
#[ignore = "requires a dedicated NVIDIA GPU, explicit opt-in and tests/gpu/burn.cu"]
fn physical_shard_enforcement() {
    use purr_net::json::{Value, parse};
    assert_eq!(std::env::var("PURR_GPU_TESTS").as_deref(), Ok("1"));
    assert!(can_run(), "a private systemd session is required");
    let burner = std::env::var_os("PURR_CUDA_BURN").expect("compile tests/gpu/burn.cu first");
    assert!(std::path::Path::new("/dev/nvidia0").exists());
    assert!(
        !std::path::Path::new("/dev/nvidia1").exists(),
        "single-card test only"
    );
    let mut identity = None;
    for policy in ["no", "yes"] {
        let c = Cluster::prepared(
            Plan {
                conf: "GresTypes=gpu,shard\nNodeName=DEFAULT Gres=gpu:1,shard:96\n".into(),
                own: format!("EnforceShards={policy}\n"),
                mem_mb: 8192,
                ..Plan::default()
            },
            reserve_port(),
        );
        std::fs::copy(&burner, c.path("burn")).unwrap();
        std::fs::write(
            c.path("gres.conf"),
            "Name=gpu File=/dev/nvidia0\nName=shard Count=96 File=/dev/nvidia0\n",
        )
        .unwrap();
        let c = c.started();
        let mut total = 0_u64;
        c.wait("physical GPU telemetry", |c| {
            let response = c.run("purr", &["gpus", "--json"]).ok();
            let view = parse(response.as_bytes()).unwrap();
            let cards = view.get("gpus").and_then(Value::as_array).unwrap();
            if cards.len() != 1 || cards[0].get("measured").and_then(Value::as_bool) != Some(true) {
                return false;
            }
            total = u64::try_from(
                cards[0]
                    .get("memory_total_mb")
                    .and_then(Value::as_i64)
                    .unwrap(),
            )
            .unwrap();
            let used = u64::try_from(
                cards[0]
                    .get("memory_used_mb")
                    .and_then(Value::as_i64)
                    .unwrap(),
            )
            .unwrap();
            assert!(
                (48_000..=131_072).contains(&total) && used + 8192 < total,
                "{response}"
            );
            let board = (
                cards[0]
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_owned(),
                total,
            );
            assert_eq!(identity.get_or_insert_with(|| board.clone()), &board);
            println!("EnforceShards={policy} initial={response}");
            true
        });
        let allowed = purr_core::shares::allowance(total, 96, 1);
        let over = allowed + 512;
        let neighbor = c.sbatch(
            &["--gres=shard:8", "--mem=2G", "--no-requeue", "-o", "other"],
            "exec ./burn 256 100 500 60 neighbor",
        );
        c.wait_file("other", "neighbor ready");
        let owner = c.sbatch(
            &["--gres=shard:1", "--mem=2G", "--no-requeue", "-o", "probe"],
            &format!("exec ./burn {over} 100 500 7 probe"),
        );
        c.wait_state(
            owner,
            &[if policy == "yes" {
                "OUT_OF_MEMORY"
            } else {
                "COMPLETED"
            }],
        );
        let peak: u64 = c.sacct(owner, "GPUMemMaxMiB").parse().unwrap();
        assert!(
            peak > allowed,
            "meter never observed the excess: {peak} <= {allowed}"
        );
        assert_eq!(c.shown(owner, "Restarts"), "0");
        assert_eq!(c.shown(neighbor, "JobState"), "RUNNING");
        if policy == "yes" {
            assert_eq!(c.sacct(owner, "ExitCode"), "0:125");
            assert!(
                c.read("probe")
                    .contains(&format!("1 of its 96 shards allow {allowed} MB"))
            );
        } else {
            assert!(c.read("probe").contains("probe done"));
        }
        println!(
            "EnforceShards={policy} allowance_mib={allowed} peak_mib={peak} output={}",
            c.read("probe")
        );
        c.run("scancel", &[&neighbor.to_string()]).ok();
        c.wait_state(neighbor, &["CANCELLED"]);
    }
}
