//! Tests of the reading of an invented AMD card from `/sys`, `/dev` and `/proc`.

use std::os::unix::fs::symlink;
use std::time::Duration;

use super::*;
use crate::meter::Source;
use crate::meter::text::descriptions;

/// An invented machine with one AMD GPU: `/sys`, `/dev` and `/proc`.
struct Amd(tempfile::TempDir);

const PCI: &str = "0000:03:00.0";

impl Amd {
    fn new() -> Self {
        let amd = Self(tempfile::tempdir().unwrap());
        amd.write("dev/dri/renderD128", "");
        amd.sys("vendor", "0x1002");
        amd.sys("uevent", &format!("DRIVER=amdgpu\nPCI_SLOT_NAME={PCI}"));
        amd.sys("mem_info_vram_total", &(16_u64 << 30).to_string());
        amd.sys("mem_info_vram_used", &(3_u64 << 30).to_string());
        amd.sys("gpu_busy_percent", "35");
        amd.sys("hwmon/hwmon4/temp1_input", "54000");
        amd.sys("hwmon/hwmon4/freq1_input", "2304000000");
        amd.sys("product_name", "Radeon Pro");
        amd
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{text}\n")).unwrap();
    }

    fn sys(&self, name: &str, text: &str) {
        self.write(&format!("sys/class/drm/renderD128/device/{name}"), text);
    }

    /// A process holds the render node open as `fd`.
    fn open(&self, pid: u32, fd: u32, info: &str) {
        let links = self.0.path().join(format!("proc/{pid}/fd"));
        std::fs::create_dir_all(&links).unwrap();
        let node = self.0.path().join("dev/dri/renderD128");
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=test fixture symlink may already exist when reopening same fd
        let _ = symlink(node, links.join(fd.to_string()));
        self.write(&format!("proc/{pid}/fdinfo/{fd}"), info);
    }

    fn kernel(&self) -> Kernel {
        let root = self.0.path();
        let found = Source::open(&root.join("dev"), &root.join("sys"), &root.join("proc"));
        let Ok(Source::Kernel(kernel)) = found else {
            panic!("not seen as a GPU of the kernel")
        };
        kernel
    }
}

/// The `fdinfo` of a client whose compute queues have run this long.
fn info(client: u32, ran_ns: u64, vram_kib: u64) -> String {
    format!(
        "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-pdev:\t{PCI}\n\
         drm-client-id:\t{client}\ndrm-engine-gfx:\t0 ns\n\
         drm-engine-compute:\t{ran_ns} ns\ndrm-engine-capacity-compute:\t4\n\
         drm-engine-dma:\t999999999999 ns\ndrm-total-vram:\t{vram_kib} KiB\n\
         drm-memory-vram:\t1 KiB\ndrm-total-gtt:\t77 MiB"
    )
}

fn of(sample: &MeterSample) -> Vec<(u32, u64, Option<u8>)> {
    let uses = sample.uses.iter();
    uses.map(|u| (u.pid, u.used_mb, u.busy)).collect()
}

const SECOND: Duration = Duration::from_secs(1);

#[test]
fn an_amd_card_is_read_from_the_kernel() {
    let amd = Amd::new();
    // One client of two processes, another with two descriptors, and an unrelated file.
    amd.open(100, 5, &info(1, 1_000_000_000, 2 << 20));
    amd.open(300, 4, &info(1, 1_000_000_000, 2 << 20));
    amd.open(200, 6, &info(2, 7, 512 << 10));
    amd.open(200, 7, &info(2, 7, 512 << 10));
    amd.write("proc/400/fdinfo/1", "pos:\t0");
    std::fs::create_dir_all(amd.0.path().join("proc/400/fd")).unwrap();
    symlink("/dev/null", amd.0.path().join("proc/400/fd/1")).unwrap();

    let mut kernel = amd.kernel();
    let start = Instant::now();
    let first = kernel.sample(start);
    let card = MeterCard {
        file: amd.0.path().join("dev/dri/renderD128"),
        mem_mb: 16 << 10,
        used_mb: 3 << 10,
        busy: Some(35),
        temp: 54,
        clock: 2304,
        energy_mj: None,
        slowed: false,
        blind: false,
    };
    assert_eq!(first.cards, [card]);
    assert_eq!(of(&first), [(100, 2048, None), (200, 512, None)]);

    amd.open(100, 5, &info(1, 1_300_000_000, 2 << 20));
    amd.open(300, 4, &info(1, 1_300_000_000, 2 << 20));
    let second = kernel.sample(start + SECOND);
    assert_eq!(of(&second), [(100, 2048, Some(30)), (200, 512, Some(0))]);
    assert!(!second.cards[0].blind, "30 of 35 percent are accounted for");

    // The card is busy with something that no client counts.
    amd.sys("gpu_busy_percent", "90");
    let third = kernel.sample(start + 2 * SECOND);
    assert!(third.cards[0].blind);
    amd.sys("gpu_busy_percent", "19");
    assert!(!kernel.sample(start + 3 * SECOND).cards[0].blind);

    // The kernel says how busy the card is only for a moment: a sample has the mean of all
    // looks since the one before, so that a short burst is not taken for a busy second.
    for busy in ["100", "0"] {
        amd.sys("gpu_busy_percent", busy);
        kernel.glance();
    }
    amd.sys("gpu_busy_percent", "20");
    let mean = kernel.sample(start + 4 * SECOND);
    assert_eq!((mean.cards[0].busy, mean.cards[0].blind), (Some(40), true));
    assert_eq!(kernel.sample(start + 5 * SECOND).cards[0].busy, Some(20));

    let mut text = String::new();
    kernel.describe(&mut text);
    let described = &descriptions(&text)[0];
    assert_eq!(described.model, "Radeon Pro");
    assert_eq!((described.mem_mb, described.pci.as_str()), (16 << 10, PCI));
}

#[test]
fn processes_that_come_or_open_the_card_later_are_found() {
    let amd = Amd::new();
    amd.write("proc/100/stat", "");
    let mut kernel = amd.kernel();
    let mut now = Instant::now();
    let mut second = |kernel: &mut Kernel| {
        now += SECOND;
        kernel
            .sample(now)
            .uses
            .iter()
            .map(|u| u.pid)
            .collect::<Vec<_>>()
    };
    assert_eq!(second(&mut kernel), []);
    // A new process is looked at at once.
    amd.open(200, 3, &info(5, 0, 0));
    assert_eq!(second(&mut kernel), [200]);
    // One that was looked at before is looked at again within a few samples.
    amd.open(100, 3, &info(6, 0, 0));
    let found = (0..SWEEP).any(|_| second(&mut kernel) == [100, 200]);
    assert!(found);
    // What is closed is gone from the next sample on.
    std::fs::remove_file(amd.0.path().join("proc/200/fdinfo/3")).unwrap();
    assert_eq!(second(&mut kernel), [100]);

    // A client that is seen for the first time may have computed for hours before: only
    // what it does from now on is counted.
    amd.open(300, 3, &info(7, 3_600_000_000_000, 0));
    let start = now + SECOND;
    assert_eq!(of(&kernel.sample(start))[1], (300, 0, Some(0)));
    amd.open(300, 3, &info(7, 3_600_200_000_000, 0));
    assert_eq!(of(&kernel.sample(start + SECOND))[1], (300, 0, Some(20)));
}

#[test]
fn a_driver_that_counts_no_time_leaves_its_card_blind() {
    let amd = Amd::new();
    std::fs::remove_file(
        amd.0
            .path()
            .join("sys/class/drm/renderD128/device/gpu_busy_percent"),
    )
    .unwrap();
    let mut kernel = amd.kernel();
    assert!(
        !kernel.sample(Instant::now()).cards[0].blind,
        "nobody there"
    );
    // Cycle counters, as some drivers have them, in place of times.
    let cycles = format!("drm-pdev:\t{PCI}\ndrm-cycles-ccs:\t5\ndrm-total-vram0:\t2 MiB");
    amd.open(100, 3, &cycles);
    let sample = kernel.sample(Instant::now());
    assert!(sample.cards[0].blind);
    assert_eq!((sample.cards[0].busy, sample.uses[0].used_mb), (None, 2));
    amd.open(100, 3, &info(1, 0, 0));
    assert!(!kernel.sample(Instant::now()).cards[0].blind);
}

#[test]
fn fdinfo_is_understood_in_its_variants() {
    let old = "drm-pdev: 0000:01:00.0\ndrm-memory-vram: 3 MiB\ndrm-memory-gtt: 9 MiB\n\
               drm-engine-render: 5 ns\ndrm-engine-copy: 100 ns\ndrm-engine-compute: 2 ns";
    let found = client(old).unwrap();
    assert_eq!((found.bytes, found.ran, found.id), (3 << 20, Some(7), None));
    let intel = "drm-pdev: 0000:01:00.0\ndrm-client-id: 4\ndrm-total-local0: 2048";
    let found = client(intel).unwrap();
    assert_eq!((found.bytes, found.ran, found.id), (2048, None, Some(4)));
    assert_eq!(client("pos: 0\nflags: 02\n"), None);
}
