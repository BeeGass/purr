//! Tests of the layouts and the lists, with made-up answers and, where there is one, a driver.

use super::*;
use std::mem::{offset_of, size_of};

#[test]
fn structures_have_the_layout_of_the_header() {
    // Measured with a C compiler on NVIDIA's `nvml.h`.
    assert_eq!(size_of::<Memory>(), 24);
    assert_eq!((size_of::<Process>(), offset_of!(Process, used)), (24, 8));
    assert_eq!(size_of::<Utilization>(), 8);
    assert_eq!(size_of::<Sample>(), 32);
    assert_eq!(
        (offset_of!(Sample, time_us), offset_of!(Sample, sm)),
        (8, 16)
    );
    assert_eq!(size_of::<Pci>(), 68);
    assert_eq!((offset_of!(Pci, domain), offset_of!(Pci, bus_id)), (16, 36));
}

fn entry(pid: u32, used: u64, gpu_instance: u32) -> Process {
    Process {
        pid,
        used,
        gpu_instance,
        compute_instance: 0,
    }
}

/// Made-up answers for a driver with one GPU divided into two slices (handles 0x10 and
/// 0x12, with nothing at the place between) and another one that is not divided.
mod fake {
    use super::*;

    pub(super) unsafe extern "C" fn mode(
        d: Device,
        current: *mut u32,
        pending: *mut u32,
    ) -> Status {
        let enabled = u32::from(d as usize == 1);
        // SAFETY: the caller gives a valid place for the current mode.
        unsafe { *current = enabled };
        // SAFETY: the caller gives a distinct valid place for pending mode.
        unsafe { *pending = enabled };
        SUCCESS
    }

    pub(super) unsafe extern "C" fn broken(_: Device, _: u32, _: *mut Device) -> Status {
        3
    }

    pub(super) unsafe extern "C" fn busy(_: Device, n: *mut u32, _: *mut Process) -> Status {
        // SAFETY: the caller provides a valid count and preinitialized entries.
        unsafe { *n = 1 };
        SUCCESS
    }

    pub(super) unsafe extern "C" fn most(_: Device, count: *mut u32) -> Status {
        // SAFETY: the caller gives a valid place.
        unsafe { *count = 7 };
        SUCCESS
    }

    pub(super) unsafe extern "C" fn by_index(_: Device, i: u32, out: *mut Device) -> Status {
        if i != 0 && i != 2 {
            return NOT_FOUND;
        }
        // SAFETY: the caller gives a valid place.
        unsafe { *out = std::ptr::without_provenance_mut(0x10 + i as usize) };
        SUCCESS
    }

    pub(super) unsafe extern "C" fn gpu_instance(d: Device, id: *mut u32) -> Status {
        // SAFETY: the caller gives a valid place.
        unsafe { *id = d as usize as u32 - 0x0f };
        SUCCESS
    }

    pub(super) unsafe extern "C" fn compute_instance(_: Device, id: *mut u32) -> Status {
        // SAFETY: the caller gives a valid place.
        unsafe { *id = 0 };
        SUCCESS
    }

    fn say(text: &str, into: *mut u8, len: u32) -> Status {
        let len = (len as usize).min(text.len() + 1);
        // SAFETY: the caller gives room for `len` bytes.
        let into = unsafe { std::slice::from_raw_parts_mut(into, len) };
        into[..len - 1].copy_from_slice(&text.as_bytes()[..len - 1]);
        into[len - 1] = 0;
        SUCCESS
    }

    pub(super) unsafe extern "C" fn uuid(d: Device, into: *mut u8, len: u32) -> Status {
        if (d as usize) < 16 {
            return say(&format!("GPU-{:x}", d as usize), into, len);
        }
        say(&format!("MIG-{:x}", d as usize), into, len)
    }

    pub(super) unsafe extern "C" fn name(_: Device, into: *mut u8, len: u32) -> Status {
        say("NVIDIA A100-SXM4-40GB MIG 1g.5gb", into, len)
    }

    pub(super) unsafe extern "C" fn memory(d: Device, out: *mut Memory) -> Status {
        let used = d as u64;
        // SAFETY: the caller gives a valid place.
        unsafe {
            *out = Memory {
                total: 5 << 30,
                free: 0,
                used,
            };
        }
        SUCCESS
    }

    pub(super) unsafe extern "C" fn processes(
        d: Device,
        n: *mut u32,
        list: *mut Process,
    ) -> Status {
        let mine = u32::from(d as usize == 0x10);
        let found = Process {
            pid: 7,
            used: 100,
            gpu_instance: 1,
            compute_instance: 0,
        };
        // SAFETY: the caller gives a valid place for the count.
        unsafe { *n = mine };
        if mine > 0 {
            // SAFETY: the caller gives room for at least one entry.
            unsafe { *list = found };
        }
        SUCCESS
    }

    pub(super) unsafe extern "C" fn shutdown() -> Status {
        SUCCESS
    }

    pub(super) unsafe extern "C" fn energy(_: Device, output: *mut u64) -> Status {
        // SAFETY: Nvml::ask supplies an initialized output slot.
        unsafe { *output = (1_u64 << 40) + 321 };
        SUCCESS
    }
}

fn made_up() -> Nvml {
    let gpu = |minor| Gpu {
        minor,
        memory: 40 << 30,
    };
    Nvml {
        devices: vec![
            (std::ptr::without_provenance_mut(1), gpu(0)),
            (std::ptr::without_provenance_mut(2), gpu(1)),
        ],
        memory: fake::memory,
        processes: fake::processes,
        shutdown: fake::shutdown,
        graphics: None,
        utilization: None,
        energy_mj: None,
        samples: None,
        temperature: None,
        clock: None,
        reasons: None,
        name: None,
        pci: None,
        index: Some(fake::most),
        mig: Some(fake::mode),
        slicing: Some(Mig {
            most: fake::most,
            by_index: fake::by_index,
            gpu_instance: fake::gpu_instance,
            compute_instance: fake::compute_instance,
            uuid: fake::uuid,
            name: fake::name,
        }),
        link_state: None,
        link_pci: None,
        link_kind: None,
    }
}

#[test]
fn idle_mig_requires_complete_quiescent_inventory() {
    let mut nvml = made_up();
    assert!(nvml.idle_mig("GPU-1").is_err());
    nvml.graphics = Some(fake::processes);
    let (gpu, ordinal, slots) = nvml.idle_mig("GPU-1").unwrap();
    assert_eq!((gpu.minor, ordinal, slots.len()), (0, 7, 2));
    assert!(nvml.idle_mig("GPU-2").is_err());
    assert!(nvml.idle_mig("GPU-3").is_err());
    nvml.graphics = Some(fake::busy);
    assert!(nvml.idle_mig("GPU-1").is_err());
    nvml.graphics = Some(fake::processes);
    nvml.processes = fake::busy;
    assert!(nvml.idle_mig("GPU-1").is_err());
    nvml.processes = fake::processes;
    nvml.slicing.as_mut().unwrap().by_index = fake::broken;
    assert!(nvml.idle_mig("GPU-1").is_err());
}

#[test]
fn an_optional_energy_counter_preserves_all_64_bits() {
    let mut nvml = made_up();
    let gpu = nvml.gpus().next().unwrap();
    assert_eq!(nvml.energy_mj(gpu), None);
    nvml.energy_mj = Some(fake::energy);
    assert_eq!(nvml.energy_mj(gpu), Some((1_u64 << 40) + 321));
}

#[test]
fn the_slices_of_a_divided_gpu_are_found_and_measured() {
    let mut nvml = made_up();
    let gpus: Vec<Gpu> = nvml.gpus().collect();
    let slices = nvml.slices(gpus[0]);
    let found: Vec<_> = slices
        .iter()
        .map(|s| (&s.uuid[..], s.gpu_instance, s.compute_instance, s.memory))
        .collect();
    let memory = 5 << 30;
    assert_eq!(found, [("MIG-10", 1, 0, memory), ("MIG-12", 3, 0, memory)]);
    assert_eq!(slices[0].name, "NVIDIA A100-SXM4-40GB MIG 1g.5gb");
    assert_eq!(nvml.slice_used(&slices[1]), Some(0x12));
    assert_eq!(nvml.slice_processes(&slices[0]), Some(vec![(7, Some(100))]));
    assert_eq!(nvml.slice_processes(&slices[1]), Some(vec![]));
    assert!(nvml.slices(gpus[1]).is_empty(), "not divided");
    // A driver without one of the functions has no slices.
    nvml.slicing = None;
    assert!(nvml.slices(gpus[0]).is_empty());
}

#[test]
fn a_process_that_computes_and_draws_is_counted_once() {
    let compute = [entry(7, 500, u32::MAX), entry(8, 100, u32::MAX)];
    let graphics = [entry(7, 500, u32::MAX), entry(9, u64::MAX, u32::MAX)];
    let all = merge(compute.iter().chain(&graphics));
    assert_eq!(all, [(7, Some(500)), (8, Some(100)), (9, None)]);
    // The same process in two GPU instances holds memory twice.
    let instances = [entry(7, 500, 1), entry(7, 200, 2), entry(7, u64::MAX, 2)];
    assert_eq!(merge(instances.iter()), [(7, Some(700))]);
}

#[test]
fn a_machine_with_the_library_reports_on_every_gpu() {
    let Ok(nvml) = Nvml::load() else {
        println!("no NVIDIA driver here, nothing to check");
        return;
    };
    for gpu in nvml.gpus() {
        assert!(gpu.memory > 1 << 20);
        assert!(nvml.memory_used(gpu).is_some_and(|used| used <= gpu.memory));
        assert!(nvml.utilization(gpu).is_none_or(|busy| busy <= 100));
        assert!(nvml.temperature(gpu).is_none_or(|t| t > 0 && t < 150));
        assert!(nvml.clock(gpu).is_none_or(|c| c > 0 && c < 10_000));
        assert!(nvml.name(gpu).is_some_and(|name| !name.is_empty()));
        // The kernel knows a device under the address, so the layout is right.
        let address = nvml.pci_address(gpu).unwrap_or_default();
        let device = std::path::Path::new("/sys/bus/pci/devices").join(&address);
        assert!(
            !address.is_empty() && device.join("vendor").exists(),
            "{address}"
        );
        let processes = nvml.processes(gpu).unwrap_or_default();
        assert!(processes.iter().all(|&(pid, _)| pid > 0));
        assert!(processes.windows(2).all(|w| w[0].0 < w[1].0), "each once");
        let computed = nvml.computed(gpu, 0).unwrap_or_default();
        assert!(computed.iter().all(|c| c.pid > 0 && c.busy <= 100));
    }
}
