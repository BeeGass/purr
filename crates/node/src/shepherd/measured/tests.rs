//! Tests of the totals that measurements add up to, of idle time and of the bound on shards.

use super::*;
use purr_core::cluster::DeviceConfig;
use purr_core::ids::GresIdx;
use purr_core::job::DeviceAlloc;

fn card(device: u16, used_mb: u64, busy: Option<u8>) -> CardUse {
    CardUse {
        device,
        mem_mb: 960,
        used_mb,
        busy,
        slowed: false,
        clock: 0,
    }
}

struct Clock {
    measured: Measured,
    now: Instant,
}

impl Clock {
    fn after(&mut self, seconds: u64, cards: &[CardUse], stopped: bool) -> u64 {
        self.now += Duration::from_secs(seconds);
        self.measured.take(cards, self.now, stopped);
        self.measured.idle.as_secs()
    }
}

fn clock() -> Clock {
    Clock {
        measured: Measured::default(),
        now: Instant::now(),
    }
}

#[test]
fn uncertain_and_stopped_intervals_do_not_dilute_utilization() {
    let mut c = clock();
    let active = card(1, 60, Some(63));
    let blind = card(1, 500, None);
    for (seconds, sample, stopped) in [
        (1, active, false),
        (1, active, false),
        (6, active, false),
        (1, blind, false),
        (1, active, false),
        (1, active, true),
        (1, active, false),
        (1, active, false),
    ] {
        c.after(seconds, &[sample], stopped);
    }
    let mut usage = Usage::default();
    c.measured.save(&mut usage);
    assert_eq!(usage.gpu_mem_mb, 500);
    let m = usage.measurements.unwrap().gpu.unwrap();
    assert_eq!(
        (m.samples, m.observed_us, m.busy_us),
        (8, 2_000_000, 1_260_000)
    );
    assert_eq!((m.average(), m.max_busy), (Some(63), Some(63)));
}

#[test]
fn totals_add_up_over_the_gpus() {
    let mut c = clock();
    c.after(1, &[card(0, 100, Some(50)), card(1, 10, Some(0))], false);
    c.after(2, &[card(0, 50, Some(100)), card(1, 200, Some(40))], false);
    let m = &c.measured;
    assert_eq!(m.gpu_us, 2_800_000);
    assert_eq!((m.peak_mb, m.busy), (250, 70));
    let memory: Vec<_> = m.memory().iter().map(|g| (g.used_mb, g.peak_mb)).collect();
    assert_eq!(memory, [(50, 100), (200, 200)]);
}

#[test]
fn slowdowns_while_running_and_the_clock_while_computing_are_kept() {
    let mut c = clock();
    let of = |device, busy, slowed, clock| CardUse {
        slowed,
        clock,
        ..card(device, 0, Some(busy))
    };
    c.after(1, &[of(0, 100, true, 1000)], false);
    assert_eq!(c.measured.mhz(), 0, "nothing has passed yet");
    c.after(1, &[of(0, 100, false, 2000), of(1, 0, true, 300)], false);
    c.after(3, &[of(0, 10, false, 1000), of(1, 50, false, 1500)], false);
    // Stopped: what slows the card down then is none of the job's.
    c.after(2, &[of(0, 0, true, 100)], true);
    c.after(2, &[of(0, 0, true, 100)], false);
    assert_eq!(c.measured.slowed_us, 3_000_000);
    // 2000 MHz for one second, 1000 and 1500 MHz for three seconds each.
    assert_eq!(c.measured.mhz(), 1357);
}

#[test]
fn idle_is_time_without_kernels_or_changes_while_running() {
    let mut c = clock();
    let quiet = [card(0, 100, Some(0))];
    assert_eq!(c.after(1, &quiet, false), 0);
    assert_eq!(c.after(3, &quiet, false), 3);
    assert_eq!(
        c.after(60, &quiet, false),
        8,
        "a gap counts as five seconds"
    );
    assert_eq!(c.after(2, &quiet, true), 8, "stopped time does not count");
    assert_eq!(
        c.after(1, &[card(0, 101, Some(0))], false),
        0,
        "memory moved"
    );
    assert_eq!(c.after(1, &[card(0, 101, Some(0))], false), 1);
    assert_eq!(
        c.after(1, &[card(0, 101, Some(1))], false),
        0,
        "a kernel ran"
    );
    assert_eq!(
        c.after(1, &[card(0, 101, None)], false),
        0,
        "nobody can tell"
    );
}

#[test]
fn an_idle_job_is_warned_once_each_time() {
    let mut c = clock();
    let quiet = [card(0, 0, Some(0))];
    let after = Duration::from_secs(2);
    for _ in 0..2 {
        c.after(1, &[card(0, 0, Some(9))], false);
        c.after(1, &quiet, false);
        assert!(!c.measured.warn(after));
        c.after(1, &quiet, false);
        assert!(c.measured.warn(after));
        c.after(1, &quiet, false);
        assert!(!c.measured.warn(after), "said already");
    }
}

#[test]
fn only_shards_bound_the_memory() {
    let device = |units| DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: Some("/dev/null".into()),
        units,
        shared_as: None,
    };
    let held = |device, units, kind| DeviceAlloc {
        kind: GresIdx(kind),
        device,
        units,
    };
    let names = ["gpu".to_owned(), "shard".to_owned()];
    // A quarter of the first GPU, and the second whole.
    let gpus = Gpus::new(
        &[device(96), device(96)],
        &[],
        &[],
        &[held(0, 24, 1), held(1, 96, 0)],
        &names,
        false,
    );
    let fits = [card(0, 240, None), card(1, 960, None)];
    assert_eq!(Measured::over_share(&fits, &gpus), None);
    let over = [card(0, 241, None), card(1, 960, None)];
    let why = Measured::over_share(&over, &gpus).unwrap();
    assert!(
        why.starts_with("used 241 MB") && why.ends_with("24 of its 96 shards allow 240 MB"),
        "{why}"
    );
}
