use super::*;

use purr_core::msg::{FoundGpu, GpuMem, GpuReport, GpuUse};

use crate::facts::fixture::{self, NOW};
use crate::nodes::fixture as node_fixture;

#[test]
fn gpu_json_reports_what_is_known_without_inventing_a_switch_count() {
    use purr_core::affinity::{Endpoint, Hca, Transport};
    let (mut cluster, jobs) = scene(None);
    let hw = Arc::make_mut(cluster.nodes[0].hardware.as_mut().unwrap());
    let io = Arc::make_mut(&mut hw.io_topology);
    let location = |dev: &str| Endpoint {
        numa: Some(2),
        root: Some("pci0000:00".into()),
        path: vec!["0000:00:01.0".into(), dev.into()],
        switches: None,
    };
    io.gpus
        .insert("/dev/nvidia0".into(), location("0000:01:00.0"));
    io.ports.push(Hca {
        name: "mlx5_3".into(),
        port: 1,
        transport: Transport::Roce,
        endpoint: location("0000:02:00.0"),
        cores: purr_core::bits::BitSet::new(),
    });
    let cards = cards(&cluster, &jobs, None, &People::default());
    let line = Json::compact(|j| j.arr("gpus", |j| json(j, &cards, "test")));
    assert!(line.contains("\"id\":\"mlx5_3:1\""), "{line}");
    assert!(line.contains("\"pci_edges\":2"));
    assert!(!line.contains("pcie_switches"));
}

/// `n2` with its one GPU shared out in 96 shards, measured, and two jobs on it.
fn scene(state: Option<GpuState>) -> (ClusterView, JobsView) {
    let mut node = node_fixture::node(1, 8);
    let hardware = Arc::make_mut(node.hardware.as_mut().unwrap());
    hardware.gpus = vec![FoundGpu {
        file: "/dev/nvidia0".into(),
        model: "A100".into(),
        mem_mb: 40_960,
        cores: purr_core::bits::BitSet::first(8),
        links: Vec::new(),
    }];
    let mut first = fixture::job(1, JobState::Running);
    fixture::start(&mut first, 1, NOW - 4000);
    let mut second = fixture::job(3, JobState::Running);
    fixture::start(&mut second, 1, NOW - 100);
    for job in [&mut first, &mut second] {
        let alloc = Arc::make_mut(job.alloc.as_mut().unwrap());
        // Shards of the one card, 24 of 96.
        alloc.nodes[0].devices[0] = purr_core::job::DeviceAlloc {
            kind: purr_core::ids::GresIdx(1),
            device: 0,
            units: 24,
        };
    }
    Arc::make_mut(second.alloc.as_mut().unwrap()).guest = true;
    node.gpus = Some(Box::new(GpuReport {
        devices: vec![state],
        runs: vec![
            GpuUse {
                run: first.run(),
                memory: vec![GpuMem {
                    device: 0,
                    used_mb: 0,
                    peak_mb: 0,
                }],
                busy: 0,
                idle: Span::from_mins(192),
                frozen: false,
            },
            GpuUse {
                run: second.run(),
                memory: vec![GpuMem {
                    device: 0,
                    used_mb: 8192,
                    peak_mb: 10_240,
                }],
                busy: 12,
                idle: Span::from_secs(0),
                frozen: true,
            },
        ],
    }));
    let cluster = ClusterView {
        nodes: vec![node],
        ..ClusterView::default()
    };
    (cluster, fixture::view(vec![second, first]))
}

fn shown(state: Option<GpuState>, wanted: Option<&[String]>) -> (Vec<Card>, String) {
    let (cluster, jobs) = scene(state);
    let people = People::of(&[(1000, "alice")]);
    let cards = cards(&cluster, &jobs, wanted, &people);
    let text = render(&cards);
    (cards, text)
}

fn measured() -> GpuState {
    GpuState {
        mem_mb: 40_960,
        used_mb: 9000,
        owners: 25,
        guests: 12,
        quiet: false,
        temp: 65,
        slowed: false,
        clock_mhz: 0,
    }
}

#[test]
fn a_card_lists_who_holds_it_and_what_they_use() {
    let (_, text) = shown(Some(measured()), None);
    let expected = "\
n2 gpu 0  A100   compute 37% (guests 12%)   memory 8.8 of 40.0 GB   65 C
  1  alice  train  holds  10.0 GB   uses 0                  idle for 3h12m
  3  alice  train  holds  10.0 GB   uses 8.0, at most 10.0  busy 12%         guest, stopped while others compute
";
    assert_eq!(text, expected);
}

#[test]
fn a_node_that_cannot_measure_says_so_and_other_nodes_can_be_left_out() {
    let (cards, text) = shown(None, None);
    assert!(
        text.starts_with("n2 gpu 0  A100   cannot be measured\n"),
        "{text}"
    );
    assert_eq!(cards[0].total_mb, 40_960, "known from the hardware");
    let (_, text) = shown(None, Some(&["n1".to_owned()]));
    assert_eq!(text, "There are no GPUs here.\n");
}

#[test]
fn json_has_a_card_with_its_jobs() {
    let (cards, _) = shown(Some(measured()), None);
    let text = Json::document(|j| j.arr("gpus", |j| json(j, &cards, "test")));
    for part in [
        "\"compute_percent\": 37,",
        "\"holds_mb\": 10240,",
        "\"idle_seconds\": 11520,",
        "\"stopped\": true\n",
    ] {
        assert!(text.contains(part), "{part:?} in\n{text}");
    }
}

#[test]
fn names_cannot_reach_the_terminal() {
    let (cluster, mut jobs) = scene(None);
    for job in &mut jobs.jobs {
        Arc::make_mut(&mut Arc::make_mut(job).spec).name = "a\nb\x1b[2J".into();
    }
    let text = render(&cards(&cluster, &jobs, None, &People::of(&[])));
    assert!(text.contains("a?b?[2J"), "{text:?}");
    assert!(!text.contains('\x1b'), "{text:?}");
}
