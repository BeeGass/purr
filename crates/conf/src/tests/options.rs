//! What single settings mean: peer clusters, sharing, history, selection and priority.

use purr_core::acct::ResetPeriod;
use purr_core::cluster::{PriorityWeights, SelectBy, Sharing};
use purr_core::time::Span;

use super::*;

#[test]
fn mail_program_is_explicit_and_recipient_domains_are_checked() {
    let read = minimal("NodeName=n\nMailProg=/run/fixture/program\nMailDomain=site.invalid");
    assert_eq!(
        read.cluster.params.mail_program.as_deref(),
        Some("/run/fixture/program")
    );
    assert_eq!(
        read.cluster.params.mail_domain.as_deref(),
        Some("site.invalid")
    );
    assert!(
        minimal("NodeName=n\nMailProg=None")
            .cluster
            .params
            .mail_program
            .is_none()
    );
    assert!(minimal("NodeName=n").cluster.params.mail_program.is_none());
    for bad in [
        "MailProg=relative",
        "MailDomain=bad..suffix",
        "MailDomain=ops@site.invalid",
    ] {
        let conf = format!("NodeName=n\nPartitionName=p Nodes=n\n{bad}");
        assert!(from(&[("slurm.conf", &conf)]).is_err());
    }
}

#[test]
fn credit_terms_are_complete_and_unambiguous() {
    let load = |text: &str| {
        from(&[
            (
                "slurm.conf",
                "NodeName=n RealMemory=1024\nPartitionName=p Nodes=n",
            ),
            ("purr.conf", text),
        ])
    };
    let terms = "Credits=5000 CpuRate=2 GpuRate=50 CheapHoursUTC=22-6 CheapPercent=50";
    let market = load(terms).unwrap().cluster.params.market.unwrap();
    assert_eq!(
        (market.allowance, market.gpu, market.percent),
        (5000, 50, 50)
    );
    assert_eq!(market.hours, (22, 6));
    assert!(load("").unwrap().cluster.params.market.is_none());
    for bad in [
        terms.replace("=5000", "=0"),
        terms.replace("22-6", "0-24"),
        terms.replace("22-6", "0-25"),
        terms.replace("22-6", "5-5"),
        terms.replace("Percent=50", "Percent=100"),
        terms.replace("CpuRate", "SomethingElse"),
        format!("{terms} cpurate=2"),
        format!("{terms}\n{terms}"),
        "Credits=10".to_owned(),
    ] {
        let err = load(&bad).unwrap_err();
        assert!(err.file.ends_with("purr.conf"), "{err}");
    }
}

#[test]
fn gpu_pairing_is_a_partition_choice_and_activates_node_sampling() {
    let base =
        "NodeName=n RealMemory=1024\nPartitionName=main Nodes=n\nPartitionName=other Nodes=n";
    let load = |own: &str| from(&[("slurm.conf", base), ("purr.conf", own)]);
    assert!(!load("").unwrap().cluster.params.node.gpu_pairing);
    let cfg = load("Partition=main GpuPairing=yes").unwrap().cluster;
    assert!(cfg.partitions[0].gpu_pairing);
    assert!(!cfg.partitions[1].gpu_pairing);
    assert!(cfg.params.node.gpu_pairing);
    assert!(load("Partition=main GpuPairing=sometimes").is_err());
}

#[test]
fn federation_needs_a_consistent_roster_and_a_separate_controller_key() {
    let load = |line: &str| {
        let local = "ClusterName=alpha\nNodeName=n RealMemory=1000\nPartitionName=p Nodes=n";
        let own = format!("PeerCluster=beta Controller=beta KeyFile=peer\n{line}");
        from(&[("slurm.conf", local), ("purr.conf", &own)])
    };
    let base = "Federation=lab Home=alpha Sites=beta,alpha KeyFile=secret";
    let loaded = load(base).unwrap();
    let policy = loaded.cluster.params.federation.unwrap();
    assert_eq!(policy.sites, ["alpha", "beta"]);
    assert!(loaded.daemon.federation_key.unwrap().ends_with("secret"));
    for invalid in [
        base.replace("secret", "peer"),
        base.replace("beta,alpha", "alpha"),
        base.replace("beta,alpha", "alpha,beta,alpha"),
        base.replace("Home=alpha", "Home=z"),
        base.replace("beta,alpha", "alpha,gamma"),
        base.replace("KeyFile=secret", ""),
        format!("{base} Home=beta"),
        format!("{base}\n{base}"),
    ] {
        assert!(load(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn unit_suffixes_apply_to_controller_time_limits_and_node_memory() {
    use purr_core::spec::MemReq;
    let request = minimal(
        "MinJobAge=1m30s\nDefMemPerCPU=1.5GiB\nNodeName=n RealMemory=8GiB TmpDisk=1.5TiB MemSpecLimit=0.5GiB",
    );
    assert_eq!(request.cluster.params.min_job_age, Span::from_secs(90));
    assert_eq!(request.cluster.params.def_mem, Some(MemReq::PerCpu(1536)));
    assert_eq!(request.cluster.nodes[0].mem_mb, 7680);
    assert_eq!(request.cluster.nodes[0].tmp_mb, 3 << 19);
    assert!(from(&[("slurm.conf", "NodeName=n RealMemory=30Q")]).is_err());
    assert!(from(&[("slurm.conf", "MinJobAge=4294967296s\nNodeName=n")]).is_err());
}

#[test]
fn seconds_minutes_and_disabled_settings_keep_distinct_meanings() {
    let read = minimal(
        "OverTimeLimit=1m30s\nJobAcctGatherFrequency=task=.25h,energy=0\n\
        SchedulerParameters=max_switch_wait=1h2m\nAuthAltTypes=auth/jwt\n\
        AuthAltParameters=max_token_lifespan=1.5h\nNodeName=n",
    );
    let p = &read.cluster.params;
    assert_eq!(p.over_time, Span::from_mins(2));
    assert_eq!(p.node.sample_every, Span::from_secs(900));
    assert_eq!(p.max_switch_wait, Span::from_secs(3720));
    assert_eq!(read.daemon.jwt.unwrap().max_lifespan, Some(5400));
    let read = minimal("OverTimeLimit=0s\nJobAcctGatherFrequency=2\nNodeName=n");
    assert_eq!(read.cluster.params.over_time, Span(0));
    assert_eq!(read.cluster.params.node.sample_every, Span::from_secs(2));
    for bad in [
        "OverTimeLimit=65536m",
        "JobAcctGatherFrequency=task=2h3d",
        "SchedulerParameters=max_switch_wait=4294967296s",
    ] {
        let conf = format!("NodeName=n\n{bad}");
        assert!(from(&[("slurm.conf", &conf)]).is_err(), "{bad}");
    }
}

#[test]
fn enabling_user_top_is_explicit_and_round_trips() {
    let read = minimal("NodeName=n");
    assert!(!read.cluster.params.enable_user_top);
    let read = minimal("SchedulerParameters=max_switch_wait=60,enable_user_top\nNodeName=n");
    assert!(read.cluster.params.enable_user_top);
    assert!(scheduler_parameters(&read.cluster.params).contains("enable_user_top"));
    assert!(
        from(&[(
            "slurm.conf",
            "SchedulerParameters=enable_user_top=no\nNodeName=n"
        )])
        .is_err()
    );
}

#[test]
fn oci_is_strictly_site_opt_in() {
    let load = |text: &str| {
        from(&[
            (
                "slurm.conf",
                "NodeName=n RealMemory=1024\nPartitionName=p Nodes=n",
            ),
            ("purr.conf", text),
        ])
    };
    for text in ["", "OciRuntime=None"] {
        assert!(
            load(text)
                .unwrap()
                .cluster
                .params
                .node
                .oci_runtime
                .is_none()
        );
    }
    assert_eq!(
        load("OciRuntime=/site/runtime")
            .unwrap()
            .cluster
            .params
            .node
            .oci_runtime
            .as_deref(),
        Some("/site/runtime")
    );
    for text in [
        "OciRuntime=runtime",
        "OciRuntime=/site/../other",
        "OciRuntime=\"/site/runtime --debug\"",
    ] {
        assert!(load(text).is_err(), "{text}");
    }
}

#[test]
fn peer_clusters() {
    let peers = |lines: &str| {
        let conf = "ClusterName=Here\nNodeName=n\n";
        from(&[("slurm.conf", conf), ("purr.conf", lines)]).map(|l| l.daemon.peers)
    };
    let one = |controller: &str| {
        let line = format!("PeerCluster=x Controller={controller} KeyFile=/k");
        peers(&line).map(|p| p[0].controller.clone().unwrap())
    };
    assert_eq!(one("ctl").unwrap(), "ctl:6817");
    assert_eq!(one("ctl:1").unwrap(), "ctl:1");
    assert_eq!(one("192.0.2.1:65535").unwrap(), "192.0.2.1:65535");
    assert_eq!(one("::1").unwrap(), "[::1]:6817");
    assert_eq!(one("[::1]").unwrap(), "[::1]:6817");
    assert_eq!(one("[::1]:7").unwrap(), "[::1]:7");
    for bad in ["ctl:", "ctl:0", "ctl:65536", ":6817", "\"\"", "a:b:c"] {
        assert!(one(bad).is_err(), "{bad}");
    }
    for (lines, what) in [
        ("PeerCluster=here KeyFile=/k", "is this cluster"),
        (
            "PeerCluster=x KeyFile=/k\nPeerCluster=X KeyFile=/j",
            "twice",
        ),
        ("PeerCluster=x Controller=c", "needs a name and a KeyFile"),
        ("PeerCluster=\"\" KeyFile=/k", "needs a name and a KeyFile"),
        ("PeerCluster=../x KeyFile=/k", "not a usable cluster name"),
        ("PeerCluster=a/b KeyFile=/k", "not a usable cluster name"),
    ] {
        let e = peers(lines).unwrap_err();
        assert!(e.text.contains(what), "{lines}: {e}");
    }
}

#[test]
fn ordinary_preemption_and_spare_grace_are_independent() {
    use purr_core::cluster::{Disposition, PreemptType};
    let conf = "PreemptType=preempt/partition_prio\nPreemptMode=REQUEUE\nPreemptExemptTime=00:02:00\n\
                NodeName=n\nPartitionName=a Nodes=n GraceTime=45\nPartitionName=b Nodes=n PreemptMode=OFF";
    let l = from(&[
        ("slurm.conf", conf),
        ("purr.conf", "Partition=a GraceTime=15"),
    ])
    .unwrap();
    assert_eq!(l.cluster.params.preempt_type, PreemptType::Partition);
    assert_eq!(l.cluster.params.preempt_exempt, Span::from_secs(120));
    let parts = &l.cluster.partitions;
    assert_eq!(parts[0].preempt, Disposition::Requeue);
    assert_eq!(parts[1].preempt, Disposition::Off);
    assert_eq!(parts[0].preempt_grace, Span::from_secs(45));
    assert_eq!(parts[0].sharing.grace, Span::from_secs(15));
    let suspend = minimal("PreemptMode=SUSPEND\nNodeName=n");
    assert_eq!(suspend.cluster.params.preempt_mode, Disposition::Suspend);
    assert!(!suspend.cluster.params.preempt_gang);
    let gang = minimal(
        "PreemptType=preempt/partition_prio\nPreemptMode=REQUEUE,GANG\n\
         NodeName=n\nPartitionName=a Nodes=n\nPartitionName=b Nodes=n PreemptMode=GANG,SUSPEND",
    );
    assert_eq!(gang.cluster.params.preempt_mode, Disposition::Requeue);
    assert!(gang.cluster.params.preempt_gang);
    assert_eq!(
        gang.cluster.params.scheduler_time_slice,
        Span::from_secs(30)
    );
    assert!(gang.cluster.partitions[0].preempt_gang);
    assert_eq!(gang.cluster.partitions[1].preempt, Disposition::Suspend);
    assert!(gang.cluster.partitions[1].preempt_gang);
    let described = describe(&gang.cluster, None);
    assert!(described.contains(&("PreemptMode".into(), "REQUEUE,GANG".into())));
    assert!(described.contains(&("SchedulerTimeSlice".into(), "30 sec".into())));
    let sliced = minimal("PreemptMode=GANG\nSchedulerTimeSlice=45\nNodeName=n");
    assert_eq!(
        sliced.cluster.params.scheduler_time_slice,
        Span::from_secs(45)
    );
    for bad in [
        "PreemptMode=random",
        "PreemptMode=CANCEL,REQUEUE",
        "SchedulerTimeSlice=0",
    ] {
        assert!(from(&[("slurm.conf", bad)]).is_err(), "{bad}");
    }
}

#[test]
fn format_six_settings_parse_and_describe() {
    let loaded = minimal(
        "DefCpuPerGPU=4\nOverTimeLimit=5\nScronParameters=enable\n\
         PreemptParameters=reclaim_licenses\nNodeName=n\n\
         PartitionName=a Nodes=n DefCpuPerGPU=8 OverTimeLimit=10\n\
         PartitionName=b Nodes=n OverTimeLimit=UNLIMITED\n\
         PartitionName=c Nodes=n DefCpuPerGPU=0",
    );
    let p = &loaded.cluster.params;
    assert_eq!(p.def_cpu_per_gpu, Some(4));
    assert!(p.scron_enabled);
    assert!(p.reclaim_licenses);
    assert_eq!(loaded.cluster.partitions[0].def_cpu_per_gpu, Some(8));
    assert_eq!(
        loaded.cluster.partitions[0].over_time,
        Some(Span::from_mins(10))
    );
    assert_eq!(
        loaded.cluster.partitions[1].over_time,
        Some(Span::UNLIMITED)
    );
    assert_eq!(loaded.cluster.partitions[2].def_cpu_per_gpu, None);
    assert_eq!(
        p.node.part_over_time.get("a").copied(),
        Some(Span::from_mins(10))
    );
    assert_eq!(
        p.node.part_over_time.get("b").copied(),
        Some(Span::UNLIMITED)
    );
    assert!(!p.node.part_over_time.contains_key("c"));
    let described = describe(&loaded.cluster, None);
    assert!(described.contains(&("DefCpuPerGPU".into(), "4".into())));
    assert!(described.contains(&("ScronParameters".into(), "enable".into())));
    assert!(described.contains(&("PreemptParameters".into(), "reclaim_licenses".into())));
    assert!(from(&[("slurm.conf", "ScronParameters=bogus\nNodeName=n")]).is_err());
    let old_reclaim = minimal("SchedulerParameters=reclaim_licenses\nNodeName=n");
    assert!(
        old_reclaim
            .notices
            .iter()
            .any(|n| { n.severe && n.text.contains("PreemptParameters=reclaim_licenses") })
    );
}

#[test]
fn partitions_can_share_what_is_idle() {
    let conf = "NodeName=n\nKillWait=7\nPartitionName=a Nodes=n GraceTime=600\n\
                PartitionName=b Nodes=n\nPartitionName=c Nodes=n";
    let read = |own: &str| from(&[("slurm.conf", conf), ("purr.conf", own)]);
    let l = read(
        "Partition=b,c Spare=yes\nPartition=c GraceTime=2m\n\
         Partition=a Compact=yes Lend=yes IdleGpuWarn=30 IdleGpuEnd=2h\nSpareBelow=35%\nSpareMargin=2G\n\
         Partition=c RequireScope=yes\nPartition=b IdleGpuEnd=90s\nLendAfter=10s\n\
         GpuMeter=/opt/meter",
    );
    let l = l.unwrap();
    let about_it = |n: &&Notice| n.place.contains("purr.conf");
    assert_eq!(l.notices.iter().filter(about_it).count(), 0);
    let sharing: Vec<Sharing> = l.cluster.partitions.iter().map(|p| p.sharing).collect();
    assert!(l.cluster.partitions[0].compact);
    assert!(!l.cluster.partitions[1].compact);
    assert!(read("Partition=a Compact=yes Spare=yes").is_err());
    let lender = Sharing {
        lend: true,
        grace: Span::from_secs(7),
        idle_warn: Some(Span::from_mins(30)),
        idle_end: Some(Span::from_mins(120)),
        ..Sharing::default()
    };
    let guests = |secs| Sharing {
        spare: true,
        grace: Span::from_secs(secs),
        ..Sharing::default()
    };
    let hasty = Sharing {
        idle_end: Some(Span::from_secs(90)),
        ..guests(7)
    };
    assert_eq!(sharing, [lender, hasty, guests(120)]);
    assert_eq!(l.cluster.params.lend_after, Span::from_secs(10));
    let after = |text: &str| {
        let own = format!("LendAfter={text}");
        read(&own).map(|l| l.cluster.params.lend_after)
    };
    assert_eq!(after("0"), Ok(Span(0)));
    assert_eq!(after("5"), Ok(Span::from_mins(5)), "as for --time");
    assert_eq!(after("infinite"), Ok(Span::UNLIMITED));
    assert!(after("soon").is_err());
    let strict: Vec<bool> = (l.cluster.partitions.iter())
        .map(|p| p.require_scope)
        .collect();
    assert_eq!(strict, [false, false, true]);
    let node = &l.cluster.params.node;
    assert_eq!((node.spare_below, node.spare_margin_mb), (35, 2048));
    assert_eq!(node.gpu_meter.as_deref(), Some("/opt/meter"));

    for (own, what) in [
        ("Partition=d Spare=yes", "no partition \"d\""),
        ("Partition=a Spare=yes Lend=yes", "nothing to lend"),
        (
            "Partition=a Spare=yes\nPartition=a Lend=yes",
            "nothing to lend",
        ),
        (
            "Partition=a IdleGpuEnd=soon",
            "invalid value for IdleGpuEnd",
        ),
        ("SpareBelow=101", "invalid value for SpareBelow"),
        ("SpareMargin=much", "invalid value for SpareMargin"),
    ] {
        let e = read(own).map(drop).unwrap_err();
        assert!(e.text.contains(what), "{own}: {e}");
        assert!(e.file.ends_with("purr.conf"), "{e}");
    }
}

#[test]
fn soak_policy_is_explicit_bounded_and_tied_to_the_cluster() {
    let read = |s: &str| {
        from(&[
            ("slurm.conf", "NodeName=n[1-2] State=SOAK"),
            ("purr.conf", s),
        ])
    };
    let basic = "Soak=yes Fabric=lo Sensor=/sys/class/thermal/thermal_zone0/temp";
    let configured = format!(
        "{basic} Peers=2 Rounds=3 MemoryMiB=16 MinFreeMiB=64 MaxCelsius=82 HeatSeconds=2 TimeoutSeconds=3 IntervalSeconds=1"
    );
    let good = read(&configured).unwrap();
    let units = read(&format!(
        "{basic} MemoryMiB=16MiB MinFreeMiB=1.5GiB HeatSeconds=2s TimeoutSeconds=1m"
    ))
    .unwrap();
    let observation = units.cluster.params.node.soak.unwrap();
    assert_eq!(observation.free_mib, 1536);
    assert_eq!(observation.timeout, Span::from_secs(60));
    let p = good.cluster.params.node.soak.unwrap();
    assert_eq!(p.peers, 2);
    assert_eq!(p.rounds, 3);
    assert_eq!(p.heat, Span::from_secs(2));
    assert_eq!(p.max_celsius, 82);
    assert_eq!(
        good.cluster.nodes[0].initial,
        purr_core::cluster::NodeAdmin::Soak
    );
    for extra in [
        "Peers=0",
        "Peers=3",
        "Rounds=65",
        "MemoryMiB=0",
        "MemoryMiB=257",
        "MinFreeMiB=0",
        "HeatSeconds=30",
        "IntervalSeconds=0",
        "Other=yes",
        "Fabric=lo",
    ] {
        assert!(read(&format!("{basic} {extra}")).is_err(), "{extra}");
    }
    for bad in [
        "",
        "Soak=no",
        "Soak=yes",
        "Soak=yes Fabric=lo Sensor=relative",
        "Soak=yes Fabric=../etc Sensor=/tmp/temp",
    ] {
        assert!(read(bad).is_err(), "{bad}");
    }
    assert!(read(&format!("{basic}\n{basic}")).is_err());
}

#[test]
fn cxl_requires_one_covered_profile_per_binding_and_enforced_memory() {
    let main = "SelectTypeParameters=CR_CPU_Memory\nNodeName=n\nPartitionName=p Nodes=n OverSubscribe=EXCLUSIVE";
    let hw = "HardwareProfile=wide Partition=p Program=/opt/manager AttachMiB=4GiB";
    let read = |pool: &str, enforce: &str| {
        from(&[
            ("slurm.conf", main),
            ("purr.conf", &format!("{hw}\n{pool}")),
            ("cgroup.conf", enforce),
        ])
    };
    let good = "CxlPool=farm CapacityMiB=8GiB Profiles=p/wide";
    let cfg = read(good, "ConstrainRAMSpace=yes").unwrap();
    assert_eq!(cfg.cluster.params.node.memory_pools[0].capacity_mib, 8192);
    assert!(read(good, "").is_err());
    for bad in [
        "CapacityMiB=1 Profiles=p/wide",
        "CapacityMiB=4096 Profiles=p/none",
        "CapacityMiB=4096 Profiles=p/wide,p/wide",
        "CapacityMiB=4096 Profiles=p/wide Other=claim",
        "Profiles=p/wide",
        "CapacityMiB=8192",
        "CapacityMiB=8192 Profiles=p/wide CapacityMiB=9000",
    ] {
        assert!(
            read(&format!("CxlPool=test {bad}"), "ConstrainRAMSpace=yes").is_err(),
            "{bad}"
        );
    }
}

#[test]
fn hardware_profiles_are_bounded_partition_policies() {
    let conf = "NodeName=n\nPartitionName=p Nodes=n OverSubscribe=EXCLUSIVE";
    let read = |s: &str| from(&[("slurm.conf", conf), ("purr.conf", s)]);
    let line = "HardwareProfile=economy Partition=p Default=yes CpuPath=/sys/constraint_0_power_limit_uw PeakUTC=23:00-06:00 PeakCpuWatts=85";
    let cfg = read(line).unwrap();
    let profile = &cfg.cluster.params.node.hardware[0];
    assert_eq!(profile.peak.unwrap().0.start, 1380);
    assert_eq!(profile.peak.unwrap().0.end, 360);
    assert!(read("HardwareProfile=large Partition=p Program=/opt/driver AttachMiB=4096").is_ok());
    let typed = read(
        "HardwareProfile=large Partition=p Program=/opt/driver AttachMiB=4GiB TimeoutSeconds=10s",
    )
    .unwrap();
    assert_eq!(typed.cluster.params.node.hardware[0].attach_mib, Some(4096));
    for bad in [
        "CpuWatts=20",
        "GpuWatts=90",
        "TimeoutSeconds=0",
        "Layout=two",
        "Slices=1",
        "Program=/opt/tool",
        "Unknown=1",
    ] {
        assert!(read(&format!("{line} {bad}")).is_err(), "{bad}");
    }
    for bad in ["24:00-00:00", "07:00-07:00", "2:00-11:00", "09:00-11:60"] {
        assert!(read(&line.replace("23:00-06:00", bad)).is_err(), "{bad}");
    }
    assert!(read(&line.replace("Default=yes", "")).is_err());
    assert!(read(&format!("{line}\n{line}")).is_err());
    assert!(
        read(&format!(
            "{line}\nHardwareProfile=x Partition=p Program=/opt/driver AttachMiB=4096"
        ))
        .is_err()
    );
    assert!(
        from(&[
            ("slurm.conf", "NodeName=n\nPartitionName=p Nodes=n"),
            ("purr.conf", line)
        ])
        .is_err()
    );
}

#[test]
fn tenant_profiles_require_complete_non_overlapping_policies() {
    let normal = "NodeName=n\nPartitionName=lab Nodes=n OverSubscribe=EXCLUSIVE\nPartitionName=other Nodes=n OverSubscribe=EXCLUSIVE";
    let line = "Tenant=dev Partition=lab TrustDomain=lab.example Root=/image Runtime=/run/private CACert=/cert CAKey=/key Program=/policy UIDBase=200000 UIDCount=10 PKey=network";
    let read = |s: &str| from(&[("slurm.conf", normal), ("purr.conf", s)]);
    assert_eq!(read("").unwrap().cluster.params.node.tenants, []);
    assert!(!read("").unwrap().cluster.params.node.require_tenant);
    assert!(read(line).is_err());
    assert!(read("RequireTenant=yes").is_err());
    assert!(read(&format!("RequireTenant=yes\n{line}")).is_err());
    let complete = format!("RequireTenant=yes\n{line}");
    let one = "NodeName=n\nPartitionName=lab Nodes=n Default=YES OverSubscribe=EXCLUSIVE";
    let full = from(&[("slurm.conf", one), ("purr.conf", &complete)]).unwrap();
    assert!(full.cluster.params.node.require_tenant);
    let implicit = from(&[("slurm.conf", one), ("purr.conf", line)]).unwrap();
    assert!(implicit.cluster.params.node.require_tenant);
    assert!(
        !read(&format!("{line}\nRequireTenant=no"))
            .unwrap()
            .cluster
            .params
            .node
            .require_tenant
    );
    let read = |s: &str| {
        from(&[
            ("slurm.conf", normal),
            ("purr.conf", &format!("RequireTenant=no\n{s}")),
        ])
    };
    assert_eq!(
        read(&format!("{line} LeaseSeconds=5m"))
            .unwrap()
            .cluster
            .params
            .node
            .tenants[0]
            .seconds,
        300
    );
    assert!(
        read(&format!(
            "{line}\nHardwareProfile=test Partition=lab Program=/opt/driver AttachMiB=512"
        ))
        .is_err()
    );
    let mut loaded = read(line).unwrap();
    let policy = &mut loaded.cluster.params.node.tenants[0];
    assert_eq!(policy.fabric.as_deref(), Some("network"));
    assert_eq!(policy.ca_key, "/key");
    policy.redact();
    assert!(
        policy.ca_key.is_empty()
            && policy.ca_cert.is_empty()
            && policy.runtime.is_empty()
            && policy.root.is_empty()
            && policy.program.is_empty()
    );
    for bad in [
        "Fabric=second",
        "UIDCount=1",
        "LeaseSeconds=0",
        "LeaseSeconds=86401",
        "Unrecognized=yes",
    ] {
        assert!(read(&format!("{line} {bad}")).is_err(), "{bad}");
    }
    for (old, new) in [
        ("/image", "/"),
        ("/key", "relative"),
        ("lab.example", "bad/domain"),
        ("200000", "0"),
        ("200000", "4294967295"),
    ] {
        assert!(read(&line.replace(old, new)).is_err(), "{new}");
    }
    let overlaps = line
        .replace("Tenant=dev", "Tenant=second")
        .replace("Partition=lab", "Partition=other");
    assert!(read(&format!("{line}\n{overlaps}")).is_err());
    assert!(
        from(&[
            ("slurm.conf", "NodeName=n\nPartitionName=lab Nodes=n"),
            ("purr.conf", line)
        ])
        .is_err()
    );
}

#[test]
fn undo_window_is_optional_finite_and_exact_to_the_second() {
    let read = |own: &str| from(&[("slurm.conf", "NodeName=n"), ("purr.conf", own)]);
    assert_eq!(read("").unwrap().cluster.params.undo_window, None);
    for (text, secs) in [("0", 0), ("0s", 0), ("30", 30), ("30s", 30), ("1m15s", 75)] {
        let loaded = read(&format!("UndoWindow={text}")).unwrap();
        assert_eq!(
            loaded.cluster.params.undo_window,
            Some(Span::from_secs(secs))
        );
        assert!(
            describe(&loaded.cluster, None).contains(&("UndoWindow".into(), format!("{secs} sec")))
        );
    }
    assert!(
        read("UndoWindow=")
            .unwrap_err()
            .text
            .contains("requires an explicit value")
    );
    for bad in ["-1", "00:15", "unlimited", "soon", "4294967296"] {
        let e = read(&format!("UndoWindow={bad}")).unwrap_err();
        assert!(
            e.text.contains("invalid value for UndoWindow"),
            "{bad}: {e}"
        );
    }
}

#[test]
fn how_long_history_is_kept() {
    let kept = |own: &str| {
        let slurm = ("slurm.conf", "NodeName=n\nPartitionName=p Nodes=n");
        from(&[slurm, ("purr.conf", own)]).map(|l| l.cluster.params.keep_history)
    };
    let days = |n: i64| Some(Span::from_mins(n * 24 * 60));
    assert_eq!(kept(""), Ok(None));
    assert_eq!(kept("KeepHistory=unlimited"), Ok(None));
    assert_eq!(
        kept("KeepHistory=2"),
        Ok(days(60)),
        "months, as PurgeJobAfter"
    );
    assert_eq!(kept("KeepHistory=12months"), Ok(days(360)));
    assert_eq!(kept("KeepHistory=90Days"), Ok(days(90)));
    assert_eq!(kept("keephistory=48hours"), Ok(days(2)));
    // Minutes and seconds are refused: who means months must not lose their records.
    for wrong in ["0", "12m", "90s", "1d12h", "days", "-1", "forever"] {
        let e = kept(&format!("KeepHistory={wrong}")).unwrap_err();
        assert!(
            e.text.contains("invalid value for KeepHistory"),
            "{wrong}: {e}"
        );
    }
}

#[test]
fn selection_and_priority_types() {
    let params = |lines: &str| minimal(&format!("NodeName=n\n{lines}")).cluster.params;
    let p = params("SelectTypeParameters=CR_CPU");
    assert_eq!((p.select, p.select_memory), (SelectBy::Cpu, false));
    let p = params("SelectTypeParameters=cr_core_memory,CR_ONE_TASK_PER_CORE");
    assert_eq!((p.select, p.select_memory), (SelectBy::Core, true));
    let p = params("PriorityType=priority/basic\nPriorityWeightAge=5");
    assert_eq!(p.weights, PriorityWeights::default());
    let p = params("PriorityWeightAge=5\nPriorityFavorSmall=YES\nDefMemPerNode=UNLIMITED");
    assert_eq!(
        (p.weights.age, p.weights.favor_small, p.def_mem),
        (5, true, None)
    );
}

#[test]
fn a_node_timeout_of_zero_is_none() {
    let shown = |l: &Loaded| {
        let all = describe(&l.cluster, None);
        let timeout = all.into_iter().find(|(name, _)| name == "SlurmdTimeout");
        timeout.unwrap().1
    };
    let never = minimal("NodeName=n\nSlurmdTimeout=0");
    assert_eq!(never.cluster.params.node_timeout, Span::UNLIMITED);
    assert_eq!(shown(&never), "0 sec");
    let some = minimal("NodeName=n\nSlurmdTimeout=30");
    assert_eq!(some.cluster.params.node_timeout, Span::from_secs(30));
    assert_eq!(shown(&some), "30 sec");
}

#[test]
fn a_host_of_no_cluster_has_only_a_purr_conf() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("purr.conf");
    let text = "PeerCluster=Lab Controller=lab.example.org KeyFile=lab.key\n\
                Include more.conf\nKeyFile=own.key\n";
    std::fs::write(&path, text).unwrap();
    let more = "PeerCluster=west Controller=w:7000 KeyFile=/keys/west\n";
    std::fs::write(dir.path().join("more.conf"), more).unwrap();
    assert!(stands_alone(&path));
    let l = load_peers(&path).unwrap();
    let peers = l.daemon.peers.iter().map(|p| {
        let controller = p.controller.as_deref().unwrap_or_default();
        (p.name.as_str(), controller, p.key_file.clone())
    });
    let lab = dir.path().join("lab.key");
    assert_eq!(
        peers.collect::<Vec<_>>(),
        [
            ("lab", "lab.example.org:6817", lab),
            ("west", "w:7000", "/keys/west".into()),
        ]
    );
    assert!(l.cluster.nodes.is_empty() && l.cluster.partitions.is_empty());
    assert_eq!(l.daemon.key_file, None);
    let ignored: Vec<&str> = l.notices.iter().map(|n| n.key.as_str()).collect();
    assert_eq!(ignored, ["KeyFile"]);
    // Beside a slurm.conf it is the file of that cluster.
    std::fs::write(dir.path().join("slurm.conf"), "").unwrap();
    assert!(!stands_alone(&path));
    assert!(!stands_alone(&dir.path().join("slurm.conf")));
}

#[test]
fn a_relative_key_file_is_meant_from_the_files_directory() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("slurm.conf");
    std::fs::write(&conf, "NodeName=n\n").unwrap();
    let own = "KeyFile=cluster.key\nPeerCluster=x KeyFile=peers/x.key\n";
    std::fs::write(dir.path().join("purr.conf"), own).unwrap();
    let daemon = load(&conf).unwrap().daemon;
    assert_eq!(daemon.key_file, Some(dir.path().join("cluster.key")));
    assert_eq!(daemon.peers[0].key_file, dir.path().join("peers/x.key"));
    // A name of no file is none, and not that of the directory.
    std::fs::write(dir.path().join("purr.conf"), "PeerCluster=x KeyFile=\"\"\n").unwrap();
    assert!(load(&conf).is_err());
}

#[test]
fn the_users_purr_conf_is_among_their_configuration_files() {
    let found = |config: &str, home: &str| {
        let set = |dir: &str| Some(OsString::from(dir)).filter(|d| !d.is_empty());
        user_file(set(config), set(home))
    };
    assert_eq!(found("/c", "/h"), Some("/c/purr/purr.conf".into()));
    let usual = Some("/h/.config/purr/purr.conf".into());
    assert_eq!(found("", "/h"), usual);
    assert_eq!(found("relative", "/h"), usual);
    assert_eq!(found("", ""), None);
}

#[test]
fn accounting_and_fair_share() {
    let lines = "AccountingStorageEnforce=safe,wckeys\n\
        PriorityDecayHalfLife=0\nPriorityCalcPeriod=1\n\
        PriorityUsageResetPeriod=Monthly\nPriorityFlags=NO_FAIR_TREE,NO_NORMAL_ALL\n\
        PriorityWeightTRES=CPU=1000,Mem=2000,GRES/gpu=3000\nPriorityWeightQOS=7\n\
        NodeName=n\n\
        PartitionName=p Nodes=n TRESBillingWeights=\"CPU=1.0,Mem=0.25G\" QOS=Gpu \
        AllowAccounts=Physics,math DenyQos=High";
    let loaded = minimal(lines);
    let params = &loaded.cluster.params;
    let policy = &params.accounting;
    let enforce = policy.enforce;
    assert!(enforce.associations && enforce.limits && enforce.safe && !enforce.qos);
    assert_eq!((policy.half_life, params.weights.qos), (Span(0), 7));
    assert_eq!(policy.calc_period, Span::from_mins(1));
    assert_eq!(policy.reset, ResetPeriod::Monthly);
    let flags = policy.flags;
    assert!(flags.classic_fair_share && flags.raw_qos && flags.raw_tres);
    let weight = |name: &str, weight| (name.to_owned(), weight);
    let tres = [("cpu", 1000), ("mem", 2000), ("gres/gpu", 3000)];
    assert_eq!(policy.tres_weights, tres.map(|(n, w)| weight(n, w)));
    let part = &loaded.cluster.partitions[0];
    // A quarter for each GB is a quarter of 1/1024 for each MB.
    let billed = [("cpu".to_owned(), 1 << 32), ("mem".to_owned(), 1 << 20)];
    assert_eq!(part.billing_weights, billed);
    assert_eq!(part.qos.as_deref(), Some("gpu"));
    assert_eq!(part.allow_accounts, ["physics", "math"]);
    assert_eq!(part.deny_qos, ["high"]);
}

#[test]
fn specialization_datacenter_defaults_and_overrides_have_one_order() {
    let load = |options: &str, line: &str| {
        let conf = format!(
            "ClusterName=c\nSlurmctldHost=localhost\n{options}\nNodeName=n Sockets=2 CoresPerSocket=4 ThreadsPerCore=2 CPUs=16 RealMemory=2048 {line}\nPartitionName=p Nodes=n\n"
        );
        from(&[
            ("slurm.conf", &conf),
            ("cgroup.conf", "ConstrainCores=yes\n"),
        ])
    };
    let high = load("AllowSpecResourcesUsage=yes", "CoreSpecCount=3").unwrap();
    assert_eq!(high.cluster.nodes[0].specialized, [7, 3, 6]);
    assert!(high.cluster.params.allow_spec_resources_usage);
    assert_eq!(high.cluster.nodes[0].usable_cpus(), 10);
    let low = load("SchedulerParameters=spec_cores_first", "CoreSpecCount=3").unwrap();
    assert_eq!(low.cluster.nodes[0].specialized, [0, 4, 1]);
    assert!(!low.cluster.params.allow_spec_resources_usage);
    assert!(scheduler_parameters(&low.cluster.params).contains("spec_cores_first"));
    let explicit = load("", "CpuSpecList=6-7,0,2-3").unwrap();
    assert_eq!(explicit.cluster.nodes[0].specialized, [3, 0, 1]);
    for bad in [
        "CpuSpecList=0-15",
        "CoreSpecCount=8",
        "CpuSpecList=16",
        "CpuSpecList=0 CoreSpecCount=1",
        "CpuSpecList=10-1",
        "CpuSpecList=1,,2",
    ] {
        assert!(load("", bad).is_err(), "{bad}");
    }
    assert!(
        from(&[(
            "slurm.conf",
            "NodeName=n CPUs=4 RealMemory=10 CoreSpecCount=1"
        )])
        .is_err()
    );
}
