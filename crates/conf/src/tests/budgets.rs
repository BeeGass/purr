//! Site budgets and their interaction with configured licences.

use purr_core::budget::Demand;

use super::*;

const SITE: &str = "ClusterName=c\nSlurmctldHost=n\nNodeName=n RealMemory=2048\n\
    PartitionName=main Nodes=n\nPartitionName=spare Nodes=n\n";

fn read(lines: &str) -> Result<Loaded, ConfError> {
    from(&[("slurm.conf", SITE), ("purr.conf", lines)])
}

#[test]
fn capacity_and_floors_are_shared_across_the_named_partitions() {
    let lines = "Budget=room_1-a Partitions=spare,main DefaultWatts=12 Watts=700 \
                 IoMiBps=200 DefaultIoMiBps=30 NetworkMbps=500 DefaultNetworkMbps=500\n\
                 Partition=spare Spare=yes\n\
                 budget=files partitions=ALL iomibps=1000000000 DefaultIoMiBps=0";
    let loaded = read(lines).unwrap();
    assert_eq!(loaded.notices, []);
    let params = loaded.cluster.params;
    assert_eq!(params.licenses, []);
    let [first, second] = &params.budgets[..] else {
        panic!("expected both budgets");
    };
    assert_eq!(first.name, "room_1-a");
    assert_eq!(first.partitions, ["spare", "main"]);
    assert_eq!(
        first.limit,
        Demand {
            watts: 700,
            io_mibps: 200,
            network_mbps: 500,
            ..Demand::default()
        }
    );
    assert_eq!(
        first.floor,
        Demand {
            watts: 12,
            io_mibps: 30,
            network_mbps: 500,
            ..Demand::default()
        }
    );
    assert_eq!(second.name, "files");
    assert_eq!(second.partitions, ["main", "spare"]);
    assert_eq!(
        second.limit,
        Demand {
            io_mibps: 1_000_000_000,
            ..Demand::default()
        }
    );
    assert_eq!(second.floor, Demand::default());
}

#[test]
fn explicit_rate_units_reserve_up_and_cap_down() {
    let site = read("Budget=x Partitions=* Watts=.2505kW IoMiBps=1.5GiB/s NetworkMbps=.5Gbps DefaultIoMiBps=513KiB/s").unwrap();
    let domain = &site.cluster.params.budgets[0];
    assert_eq!(domain.limit.watts, 250);
    assert_eq!(domain.limit.io_mibps, 1536);
    assert_eq!(domain.limit.network_mbps, 500);
    assert_eq!(domain.floor.io_mibps, 1);
    for bad in [
        "Watts=.5W",
        "NetworkMbps=1GBps",
        "IoMiBps=1Mbps",
        "IoMiBps=1KiB/s",
    ] {
        assert!(
            read(&format!("Budget=y Partitions=main {bad}")).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_budget_with_an_invalid_field_cannot_be_applied_in_part() {
    for (line, what) in [
        ("Budget=\"\" Partitions=ALL Watts=1", "name"),
        ("Budget=x.z Partitions=ALL Watts=1", "name"),
        ("Budget=x Partitions=ALL Watts=1 Budget=y", "twice"),
        ("Budget=x Watts=1", "Partitions"),
        ("Budget=x Partitions=\"\" Watts=1", "partition"),
        ("Budget=x Partitions=spare,main,spare Watts=1", "twice"),
        ("Budget=x Partitions=main,,spare Watts=1", "partition"),
        ("Budget=x Partitions=main,ALL Watts=1", "ALL"),
        ("Budget=x Partitions=other Watts=1", "other"),
        ("Budget=x Partitions=ALL", "capacity"),
        ("Budget=x Partitions=ALL Watts=1 Watts=2", "twice"),
        ("Budget=x Partitions=ALL Watts=0 IoMiBps=1", "Watts"),
        ("Budget=x Partitions=ALL Watts=-1", "Watts"),
        ("Budget=x Partitions=ALL IoMiBps=1.5", "IoMiBps"),
        (
            "Budget=x Partitions=ALL NetworkMbps=1000000001",
            "NetworkMbps",
        ),
        (
            "Budget=x Partitions=ALL Watts=1 DefaultWatts=2",
            "DefaultWatts",
        ),
        (
            "Budget=x Partitions=ALL Watts=1 DefaultIoMiBps=2",
            "DefaultIoMiBps",
        ),
        (
            "Budget=x Partitions=ALL NetworkMbps=1 DefaultNetworkMbps=2",
            "DefaultNetworkMbps",
        ),
        (
            "Budget=x Partitions=ALL Watts=1 DefaultWatts=0 defaultwatts=1",
            "twice",
        ),
        ("Budget=x Partitions=ALL Watts=1 Unknown=1", "Unknown"),
    ] {
        let e = read(&format!("# capacity\n{line}")).unwrap_err();
        assert!(e.file.ends_with("purr.conf") && e.line == 2, "{e}");
        assert!(e.text.contains(what), "{line}: {e}");
    }
    let e =
        read("Budget=r Partitions=ALL Watts=4\nBudget=r Partitions=main IoMiBps=1").unwrap_err();
    assert!(e.text.contains("twice"), "{e}");
    assert_eq!(e.line, 2);
}

#[test]
fn the_budget_licence_prefix_belongs_to_the_scheduler() {
    let text = format!("{SITE}Licenses=solver:2,purr.budget.room.watts:4");
    let error = from(&[("slurm.conf", &text)]).unwrap_err();
    assert!(error.text.contains("purr.budget."), "{error}");
    assert!(error.file.ends_with("slurm.conf"));
    let text = format!("{SITE}Licenses=purr.budgets:1,solver:2,solver:1");
    let params = from(&[("slurm.conf", &text)]).unwrap().cluster.params;
    assert_eq!(
        params.licenses,
        [("purr.budgets".to_owned(), 1), ("solver".to_owned(), 3)]
    );
    assert_eq!(params.budgets, []);
}

#[test]
fn licences_and_only_nonzero_budget_dimensions_share_the_pool_index_space() {
    use std::fmt::Write as _;

    let text = format!("{SITE}Licenses=solver:2,solver:1");
    let mut lines = String::new();
    for i in 0..21_844 {
        writeln!(
            lines,
            "Budget=r{i} Partitions=main Watts=1 IoMiBps=1 NetworkMbps=1"
        )
        .unwrap();
    }
    lines.push_str("Budget=last Partitions=main Watts=1 IoMiBps=1\n");
    let load = |lines: &str| from(&[("slurm.conf", &text), ("purr.conf", lines)]);
    let params = load(&lines).unwrap().cluster.params;
    assert_eq!(params.budgets.len(), 21_845);
    assert_eq!(params.licenses.len(), 1);
    lines.push_str("Budget=extra Partitions=main Watts=1\n");
    let e = load(&lines).unwrap_err();
    assert!(e.text.contains("65535"), "{e}");
    assert_eq!(e.line, 21_846);
}
