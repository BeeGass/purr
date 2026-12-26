//! Keeping the processes of a cgroup away from device files, with an eBPF program that is
//! small enough to write by hand.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

const PROG_LOAD: libc::c_int = 5;
const PROG_ATTACH: libc::c_int = 8;
const PROG_TYPE_CGROUP_DEVICE: u32 = 15;
const CGROUP_DEVICE: u32 = 6;
const ALLOW_MULTI: u32 = 2;
/// The type of a character device, in the lower half of `access_type`.
const CHAR_DEVICE: i32 = 2;

/// `struct bpf_insn`; `regs` holds the destination in its low half.
#[repr(C)]
#[derive(Clone, Copy)]
struct Insn {
    code: u8,
    regs: u8,
    off: i16,
    imm: i32,
}

#[repr(C)]
struct LoadAttr {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
    prog_name: [u8; 16],
    prog_ifindex: u32,
    expected_attach_type: u32,
}

#[repr(C)]
struct AttachAttr {
    target_fd: u32,
    attach_bpf_fd: u32,
    attach_type: u32,
    attach_flags: u32,
}

/// Returns 0, which refuses, for the listed character devices and 1 for everything else.
fn program(denied: &[(u32, u32)]) -> Vec<Insn> {
    let insn = |code, dst: u8, src: u8, off, imm| Insn {
        code,
        regs: dst | src << 4,
        off,
        imm,
    };
    // Register 1 points to { access_type, major, minor }.
    let load = |to, at| insn(0x61, to, 1, at, 0);
    let skip_unless_equal = |reg, value, n| insn(0x55, reg, 0, n, value);
    let answer = |value| [insn(0xb7, 0, 0, 0, value), insn(0x95, 0, 0, 0, 0)];
    let mut p = vec![
        load(2, 0),
        load(3, 4),
        load(4, 8),
        insn(0x57, 2, 0, 0, 0xffff),
    ];
    for &(major, minor) in denied {
        p.push(skip_unless_equal(2, CHAR_DEVICE, 4));
        p.push(skip_unless_equal(3, major as i32, 3));
        p.push(skip_unless_equal(4, minor as i32, 2));
        p.extend(answer(0));
    }
    p.extend(answer(1));
    p
}

fn bpf<T>(command: libc::c_int, attr: &T) -> io::Result<libc::c_long> {
    // SAFETY: `attr` is valid for its size, which is what the kernel is told.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            command,
            std::ptr::from_ref(attr),
            size_of::<T>(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(rc)
}

/// Stops the processes of a cgroup, and of every cgroup below it, from opening some
/// character devices, given as (major, minor). Needs root.
pub fn deny_devices(cgroup: BorrowedFd<'_>, denied: &[(u32, u32)]) -> io::Result<()> {
    let code = program(denied);
    let license = c"MIT";
    let load = LoadAttr {
        prog_type: PROG_TYPE_CGROUP_DEVICE,
        insn_cnt: code.len() as u32,
        insns: code.as_ptr() as u64,
        license: license.as_ptr() as u64,
        log_level: 0,
        log_size: 0,
        log_buf: 0,
        kern_version: 0,
        prog_flags: 0,
        prog_name: *b"purr_devices\0\0\0\0",
        prog_ifindex: 0,
        expected_attach_type: CGROUP_DEVICE,
    };
    let fd = bpf(PROG_LOAD, &load)?;
    // SAFETY: a successful load returns a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    let attach = AttachAttr {
        target_fd: cgroup.as_raw_fd() as u32,
        attach_bpf_fd: fd.as_raw_fd() as u32,
        attach_type: CGROUP_DEVICE,
        attach_flags: ALLOW_MULTI,
    };
    // The cgroup keeps the program; closing our descriptor does not detach it.
    bpf(PROG_ATTACH, &attach)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the program the way the kernel would for one access, to check its jumps.
    fn verdict(denied: &[(u32, u32)], kind: u32, major: u32, minor: u32) -> u64 {
        let ctx = [
            u64::from(kind | 7 << 16),
            u64::from(major),
            u64::from(minor),
        ];
        let code = program(denied);
        let mut r = [0_u64; 11];
        let mut pc = 0;
        loop {
            let i = code[pc];
            let (dst, imm) = (usize::from(i.regs & 15), i.imm as u64);
            pc += 1;
            match i.code {
                0x61 => r[dst] = ctx[i.off as usize / 4],
                0x57 => r[dst] &= imm,
                0x55 if r[dst] != imm => pc += i.off as usize,
                0x55 => {}
                0xb7 => r[dst] = imm,
                0x95 => return r[0],
                other => panic!("unexpected instruction {other:#x}"),
            }
        }
    }

    #[test]
    fn only_the_listed_character_devices_are_refused() {
        let denied = [(195, 1), (226, 129)];
        for (major, minor) in denied {
            assert_eq!(verdict(&denied, 2, major, minor), 0);
            assert_eq!(verdict(&denied, 1, major, minor), 1, "a block device");
        }
        for (major, minor) in [(195, 0), (195, 129), (226, 1), (1, 3)] {
            assert_eq!(verdict(&denied, 2, major, minor), 1, "{major}:{minor}");
        }
        assert_eq!(verdict(&[], 2, 195, 1), 1);
    }
}
