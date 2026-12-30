//! Integration tests for headless `purr top` dashboard aggregation, filtering, text/JSON
//! rendering, 10k-job scale, GPU/MIG/lent-spare accounting, node heatmap states, and HA health.

use std::sync::Arc;

use purr_cli::facts::People;
use purr_cli::top::dashboard::{
    DashboardFilter, DashboardSnapshot, HaHealth, HaRole, NodeHeatmapState, render_dashboard,
    render_dashboard_json,
};
use purr_core::bits::BitSet;
use purr_core::cluster::{DeviceConfig, NodeAdmin, NodeConfig, PartitionConfig, Sharing};
use purr_core::ids::{GresIdx, JobId, NodeIdx, PartIdx};
use purr_core::job::{Alloc, DeviceAlloc, Exit, Job, JobState, NodeAlloc, NodeEnd, Reason, Usage};
use purr_core::msg::{GpuReport, GpuState, NodeReason, NodeStatus};
use purr_core::spec::{Cred, JobSpec};
use purr_core::time::{Span, Time};
use purr_core::view::{ClusterView, JobsView, Names, NodeView, StatsView};

fn make_node(idx: u32, name: &str, admin: NodeAdmin, responding: bool) -> NodeView {
    NodeView {
        node: NodeIdx(idx),
        config: Arc::new(NodeConfig::simple(name, 8, 2, 65_536)),
        status: NodeStatus {
            admin,
            reason: None,
        },
        hardware: None,
        responding,
        seen: None,
        alloc_cpus: 0,
        alloc_mem_mb: 0,
        alloc_devices: Vec::new(),
        alloc_counts: Vec::new(),
        jobs: 0,
        completing: false,
        planned: false,
        free_mem_mb: 65_536,
        load: 0,
        gpus: None,
        health: None,
        reboot: None,
    }
}

fn make_job(id: u32, uid: u32, part: u16, state: JobState, guest: bool) -> Arc<Job> {
    let spec = JobSpec {
        name: format!("job-{id}"),
        cred: Cred {
            uid,
            gid: uid,
            groups: Vec::new(),
        },
        ..JobSpec::default()
    };
    let alloc = matches!(state, JobState::Running | JobState::Suspended).then(|| {
        Arc::new(Alloc {
            nodes: vec![NodeAlloc {
                application: None,
                node: NodeIdx(0),
                cores: BitSet::first(2),
                cpus: 4,
                mem_mb: 4096,
                tasks: 1,
                devices: if guest {
                    vec![DeviceAlloc {
                        kind: GresIdx(0),
                        device: 0,
                        units: 1,
                    }]
                } else {
                    Vec::new()
                },
                counts: Vec::new(),
            }],
            guest,
            ..Alloc::default()
        })
    });
    Arc::new(Job {
        id: JobId(id),
        array: None,
        spec: Arc::new(spec),
        parts: vec![PartIdx(part)],
        state,
        ending: None,
        reason: Reason::None,
        note: None,
        hold: None,
        priority: 1_000_000,
        priority_fixed: false,
        submit: Time::from_secs(1_800_000_000),
        eligible: Time::from_secs(1_800_000_000),
        start: None,
        end: None,
        limit: Span::from_mins(30),
        uncut: None,
        attempt: 0,
        launch_failures: 0,
        alloc,
        active: BitSet::new(),
        exit: Exit::default(),
        cancelled_by: None,
        usage: Usage::default(),
        steps: Vec::new(),
        tail: None,
        machines: Vec::new(),
        node_end: NodeEnd::Ended,
        suspended: None,
        suspended_for: Span(0),
        work: None,
        trace: None,
        accrual: None,
        suspend_cause: None,
        resumed_at: None,
    })
}

fn empty_views() -> (ClusterView, JobsView) {
    let cluster = ClusterView {
        now: Time::from_secs(1_800_000_000),
        name: "empty".to_owned(),
        ..ClusterView::default()
    };
    let jobs = JobsView {
        now: cluster.now,
        names: Names {
            cluster: "empty".to_owned(),
            ..Names::default()
        },
        ..JobsView::default()
    };
    (cluster, jobs)
}

#[test]
fn empty_cluster_renders_text_and_json_cleanly() {
    let (cluster, jobs) = empty_views();
    let filter = DashboardFilter::default();
    let people = People::default();
    let snap = DashboardSnapshot::from_views(&cluster, &jobs, None, None, &people, &filter);
    assert_eq!(snap.total_running, 0);
    assert_eq!(snap.total_pending, 0);
    assert_eq!(snap.total_nodes, 0);

    let text = render_dashboard(&snap, &filter, 80);
    assert!(text.contains("purr top dashboard  empty"));
    assert!(text.contains("Partitions:\n  (none)"));
    assert!(text.contains("Nodes:\n  idle=0"));

    let json = render_dashboard_json(&snap, &filter);
    assert!(json.contains("\"cluster\": \"empty\""));
    assert!(json.contains("\"running\": 0"));
    assert!(json.contains("\"ha\": null"));
}

#[test]
fn gpu_lending_mig_node_states_ha_header_and_filters() {
    let mut n_idle = make_node(0, "n0", NodeAdmin::Up, true);
    let mut cfg0 = (*n_idle.config).clone();
    cfg0.devices = vec![
        DeviceConfig {
            kind: "gpu".to_owned(),
            model: Some("h100".to_owned()),
            file: Some("/dev/nvidia0".to_owned()),
            units: 1,
            shared_as: None,
        },
        DeviceConfig {
            kind: "mig".to_owned(),
            model: Some("1g.10gb".to_owned()),
            file: Some("/dev/nvidia-caps/nvidia-cap12".to_owned()),
            units: 4,
            shared_as: Some("mig".to_owned()),
        },
    ];
    n_idle.config = Arc::new(cfg0);
    n_idle.alloc_devices = vec![1, 2];
    n_idle.gpus = Some(Box::new(GpuReport {
        devices: vec![
            Some(GpuState {
                mem_mb: 81_920,
                used_mb: 40_960,
                owners: 60,
                guests: 25,
                quiet: false,
                temp: 55,
                slowed: true,
                clock_mhz: 1800,
            }),
            None,
        ],
        runs: Vec::new(),
    }));

    let mut n_mixed = make_node(1, "n1", NodeAdmin::Up, true);
    n_mixed.alloc_cpus = 4;
    n_mixed.alloc_mem_mb = 8192;
    n_mixed.jobs = 1;

    let mut n_alloc = make_node(2, "n2", NodeAdmin::Up, true);
    n_alloc.alloc_cpus = 16;
    n_alloc.alloc_mem_mb = 65_536;
    n_alloc.jobs = 2;

    let n_drain = make_node(3, "n3", NodeAdmin::Drain, true);
    let n_down = make_node(4, "n4", NodeAdmin::Down, false);
    let mut n_pwr = make_node(5, "n5", NodeAdmin::Down, false);
    n_pwr.status.reason = Some(NodeReason {
        text: "power-save idle window".to_owned(),
        uid: 0,
        at: Time::from_secs(1_800_000_000),
        silent: false,
    });

    let mut gpu_part = PartitionConfig::simple(
        "gpu",
        vec!["n0".into(), "n1".into(), "n2".into(), "n3".into()],
    );
    gpu_part.sharing = Sharing {
        lend: true,
        spare: false,
        ..Sharing::default()
    };
    let mut spare_part = PartitionConfig::simple("spare", vec!["n4".into(), "n5".into()]);
    spare_part.default = false;
    spare_part.sharing = Sharing {
        spare: true,
        lend: false,
        ..Sharing::default()
    };

    let cluster = ClusterView {
        now: Time::from_secs(1_800_000_000),
        name: "prod".to_owned(),
        nodes: vec![n_idle, n_mixed, n_alloc, n_drain, n_down, n_pwr],
        partitions: vec![gpu_part, spare_part],
        ..ClusterView::default()
    };
    let jobs = JobsView {
        now: cluster.now,
        names: Names {
            cluster: "prod".to_owned(),
            nodes: Arc::new(vec![
                "n0".into(),
                "n1".into(),
                "n2".into(),
                "n3".into(),
                "n4".into(),
                "n5".into(),
            ]),
            partitions: Arc::new(vec!["gpu".into(), "spare".into()]),
            gres: Arc::new(vec!["gpu".into()]),
        },
        jobs: vec![
            make_job(1, 1000, 0, JobState::Running, false),
            make_job(2, 1001, 1, JobState::Running, true),
            make_job(3, 1000, 0, JobState::Pending, false),
        ],
        users: vec![(1000, "alice".into()), (1001, "bob".into())],
        ..JobsView::default()
    };
    let ha = HaHealth {
        role: HaRole::Leader,
        epoch: Some(19),
        replica_lag_ms: Some(4),
        wal_batches: 512,
        wal_bytes: 1_048_576,
        wal_avg_sync_us: Some(250),
    };
    let people = People::default();
    let filter = DashboardFilter::default();
    let snap = DashboardSnapshot::from_views(&cluster, &jobs, None, Some(ha), &people, &filter);

    assert_eq!(snap.node_states[0].state, NodeHeatmapState::Idle);
    assert_eq!(snap.node_states[1].state, NodeHeatmapState::Mixed);
    assert_eq!(snap.node_states[2].state, NodeHeatmapState::Allocated);
    assert_eq!(snap.node_states[3].state, NodeHeatmapState::Draining);
    assert_eq!(snap.node_states[4].state, NodeHeatmapState::Down);
    assert_eq!(snap.node_states[5].state, NodeHeatmapState::PowerSave);
    assert_eq!(snap.gpu.total_gpus, 1);
    assert_eq!(snap.gpu.allocated_gpus, 1);
    assert_eq!(snap.gpu.throttled_gpus, 1);
    assert_eq!(snap.gpu.mig_allocated, 2);
    assert_eq!(snap.gpu.mig_total, 4);
    assert_eq!(snap.gpu.spare_guest_jobs, 1);
    assert_eq!(snap.gpu.spare_guest_cpus, 4);
    assert_eq!(snap.gpu.spare_guest_gpus, 1);
    assert_eq!(snap.gpu.lent_gpu_devices, 1);
    assert_eq!(snap.gpu.lending_partitions, 1);
    assert_eq!(snap.gpu.spare_partitions, 1);

    let text = render_dashboard(&snap, &filter, 100);
    assert!(text.contains("role=leader  epoch=19  replica_lag=4ms"));
    assert!(text.contains("wal_batches=512  wal_bytes=1048576  wal_sync_avg=250us"));
    assert!(text.contains(".m#dX~"));
    assert!(text.contains("mig 2/4"));
    assert!(text.contains("lend"));
    assert!(text.contains("spare"));

    // Filter by partition, user, and state.
    let part_filter = DashboardFilter {
        partition: Some("gpu".to_owned()),
        user: Some("alice".to_owned()),
        state: Some("PD".to_owned()),
    };
    let filtered =
        DashboardSnapshot::from_views(&cluster, &jobs, None, None, &people, &part_filter);
    assert_eq!(filtered.total_pending, 1);
    assert_eq!(filtered.total_running, 0);
    assert_eq!(filtered.partitions.len(), 1);
    assert_eq!(filtered.total_nodes, 4);

    let json = render_dashboard_json(&snap, &filter);
    assert!(json.contains("\"role\": \"leader\""));
    assert!(json.contains("\"epoch\": 19"));
    assert!(json.contains("\"heatmap\": \".m#dX~\""));
    assert!(json.contains("\"mig_allocated\": 2"));
    assert!(json.contains("\"spare_guest_jobs\": 1"));
}

#[test]
fn ten_thousand_jobs_aggregate_and_render_with_wal_stats() {
    let cluster = ClusterView {
        now: Time::from_secs(1_800_000_000),
        name: "scale".to_owned(),
        nodes: vec![make_node(0, "n0", NodeAdmin::Up, true)],
        partitions: vec![PartitionConfig::simple("main", vec!["n0".into()])],
        ..ClusterView::default()
    };
    let mut job_list = Vec::with_capacity(10_000);
    for id in 1..=10_000_u32 {
        let state = if id % 4 == 0 {
            JobState::Running
        } else {
            JobState::Pending
        };
        job_list.push(make_job(id, 1000 + (id % 5), 0, state, false));
    }
    let jobs = JobsView {
        now: cluster.now,
        names: Names {
            cluster: "scale".to_owned(),
            nodes: Arc::new(vec!["n0".into()]),
            partitions: Arc::new(vec!["main".into()]),
            gres: Arc::new(vec!["gpu".into()]),
        },
        jobs: job_list,
        users: (0..5_u32).map(|i| (1000 + i, format!("u{i}"))).collect(),
        ..JobsView::default()
    };
    let stats = StatsView {
        log: [100, 4096, 15_000],
        ..StatsView::default()
    };
    let people = People::default();
    let filter = DashboardFilter::default();
    let snap = DashboardSnapshot::from_views(&cluster, &jobs, Some(&stats), None, &people, &filter);

    assert_eq!(snap.total_running, 2500);
    assert_eq!(snap.total_pending, 7500);
    assert_eq!(snap.total_filtered_jobs, 10_000);
    assert_eq!(snap.ha.as_ref().and_then(|h| h.wal_avg_sync_us), Some(150));

    let text = render_dashboard(&snap, &filter, 80);
    assert!(text.contains("running=2500  pending=7500  matched=10000"));
    assert!(text.contains("wal_sync_avg=150us"));

    let user_filter = DashboardFilter {
        user: Some("u0".to_owned()),
        ..DashboardFilter::default()
    };
    let by_user =
        DashboardSnapshot::from_views(&cluster, &jobs, Some(&stats), None, &people, &user_filter);
    assert_eq!(by_user.total_filtered_jobs, 2000);
}
