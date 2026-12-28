//! A private controller, node and meter. Job scripts use only their device
//! indices and ordinary files. No accelerator or driver is needed.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::{Site, hostname, until};
use rustix::process::Signal;

const METER: &str = r#"
cd "$(dirname "$0")"
if [ "$1" = --describe ]; then
    echo 'gpu /dev/null memory 1000'
    echo 'gpu /dev/zero memory 1000'
    exit 0
fi
while :; do
    echo 'gpu /dev/null memory 1000 used 200'
    echo 'gpu /dev/zero memory 1000 used 200'
    for name in compute hot memory; do
        [ -s "$name.job" ] || continue
        read -r pid gpu < "$name.job" || continue
        case "$gpu" in
            0) card=/dev/null ;;
            1) card=/dev/zero ;;
            *) continue ;;
        esac
        if [ "$name" = memory ]; then
            sm=10
            hbm=90
        else
            sm=90
            hbm=10
        fi
        echo "use $card pid $pid used 200 busy $sm hbm $hbm tensor $sm pcie 8 nvlink 2"
        echo x >> "$name.samples"
    done
    echo end
    sleep 0.1
done
"#;

#[test]
fn the_meter_teaches_the_next_controller_where_the_workload_fits() {
    let host = hostname();
    let site_conf =
        format!("SlurmctldHost={host}\nGresTypes=gpu,shard\nSelectTypeParameters=CR_CPU");
    let node = format!("NodeName={host} CPUs=4 RealMemory=4000 Gres=gpu:2,shard:20");
    let mut site = Site::new(&node, &site_conf);
    let meter = site.script("meter", METER);
    let own = format!("GpuMeter={meter}\nPartition=main GpuPairing=yes\n");
    std::fs::write(site.path("purr.conf"), own).unwrap();
    std::fs::write(site.path("gres.conf"), "Name=gpu File=/dev/null\nName=gpu File=/dev/zero\nName=shard Count=10 File=/dev/null\nName=shard Count=10 File=/dev/zero\n").unwrap();
    let launch = |site: &Site, name: &str, units| {
        let script = r#"echo "$$ $SLURM_JOB_GPUS" > "$SLURM_JOB_NAME.job"
while [ ! -s "$SLURM_JOB_NAME.stop" ]; do sleep 0.05; done"#;
        site.text(
            "sbatch",
            &[
                "--parsable",
                "-J",
                name,
                "-t1",
                &format!("--gres=shard:{units}"),
                "--wrap",
                script,
            ],
        )
        .trim()
        .to_owned()
    };
    let samples = |site: &Site, name: &str| {
        until("at least five meter samples", || {
            let file = site.path(&format!("{name}.samples"));
            (std::fs::metadata(file).ok()?.len() >= 10).then_some(())
        });
    };
    let at = |name: &str, site: &Site| {
        let record = std::fs::read_to_string(site.path(&format!("{name}.job"))).unwrap();
        record.split_whitespace().nth(1).unwrap().to_owned()
    };
    let daemon = site.start("daemon", "a", &[]);
    let learned = launch(&site, "compute", 4);
    samples(&site, "compute");
    std::fs::write(site.path("compute.stop"), "done").unwrap();
    site.finish(&learned);
    std::fs::rename(site.path("compute.job"), site.path("trained")).unwrap();
    site.signal(daemon, Signal::KILL);
    site.reap(daemon);
    site.start("daemon", "a", &[]);
    launch(&site, "hot", 6);
    samples(&site, "hot");
    launch(&site, "memory", 6);
    samples(&site, "memory");
    assert_eq!(at("hot", &site), "0");
    assert_eq!(at("memory", &site), "1");
    let placed = launch(&site, "compute", 4);
    site.finish(&placed);
    assert_eq!(at("compute", &site), "1");
}
