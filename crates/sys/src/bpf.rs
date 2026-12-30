//! Small cgroup eBPF programs for device access and tenant connections.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

const PROG_LOAD: libc::c_int = 5;
const PROG_ATTACH: libc::c_int = 8;
const PROG_TYPE_CGROUP_DEVICE: u32 = 15;
const CGROUP_DEVICE: u32 = 6;
const PROG_TYPE_CGROUP_SOCK_ADDR: u32 = 18;
const CGROUP_INET4_CONNECT: u32 = 10;
const CGROUP_INET6_CONNECT: u32 = 11;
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
fn program(denied: &[(u32, u32)], only: Option<(u32, &[u32])>) -> Vec<Insn> {
    let insn = |code, dst: u8, src: u8, off, imm| Insn {
        code,
        regs: if cfg!(target_endian = "big") {
            src | dst << 4
        } else {
            dst | src << 4
        },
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
    if let Some((major, allowed)) = only {
        // One additional allowlist for a character-device major, including
        // minors absent at launch. The caller bounds the jump distance.
        let block = 3 * allowed.len() as i16 + 2;
        p.push(skip_unless_equal(2, CHAR_DEVICE, block + 1));
        p.push(skip_unless_equal(3, major as i32, block));
        for &minor in allowed {
            p.push(skip_unless_equal(4, minor as i32, 2));
            p.extend(answer(1));
        }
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
    attach(cgroup, &program(denied, None))
}

/// Restrict this character-device major to the listed minors, in addition
/// to any existing cgroup rules. All other majors pass this filter.
pub fn allow_only_minors(cgroup: BorrowedFd<'_>, major: u32, allowed: &[u32]) -> io::Result<()> {
    if allowed.len() > 128 {
        return Err(io::Error::other("too many allowed device minors"));
    }
    attach(cgroup, &program(&[], Some((major, allowed))))
}

fn attach(cgroup: BorrowedFd<'_>, code: &[Insn]) -> io::Result<()> {
    install(
        cgroup,
        code,
        PROG_TYPE_CGROUP_DEVICE,
        CGROUP_DEVICE,
        *b"purr_devices\0\0\0\0",
    )
}

fn install(
    cgroup: BorrowedFd<'_>,
    code: &[Insn],
    kind: u32,
    hook: u32,
    name: [u8; 16],
) -> io::Result<()> {
    let license = c"MIT";
    let load = LoadAttr {
        prog_type: kind,
        insn_cnt: code.len() as u32,
        insns: code.as_ptr() as u64,
        license: license.as_ptr() as u64,
        log_level: 0,
        log_size: 0,
        log_buf: 0,
        kern_version: 0,
        prog_flags: 0,
        prog_name: name,
        prog_ifindex: 0,
        expected_attach_type: hook,
    };
    let fd = bpf(PROG_LOAD, &load)?;
    // SAFETY: a successful load returns a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    let attach = AttachAttr {
        target_fd: cgroup.as_raw_fd() as u32,
        attach_bpf_fd: fd.as_raw_fd() as u32,
        attach_type: hook,
        attach_flags: ALLOW_MULTI,
    };
    // The cgroup keeps the program; closing our descriptor does not detach it.
    bpf(PROG_ATTACH, &attach)?;
    Ok(())
}

/// One fresh, empty job cgroup, before any processes can enter it. On
/// partial attachment failure the caller must discard the whole group.
/// The namespace packet filter also covers datagrams, established sockets
/// and expiration after a process has completed connect(2).
///
/// # Errors
/// Returns an error if `host` is not private, `ports` is empty, exceeds 64
/// entries, or contains `0`, or if loading or attaching either eBPF program fails.
pub fn tenant_gateway(
    cgroup: BorrowedFd<'_>,
    host: std::net::Ipv4Addr,
    ports: &[u16],
) -> io::Result<()> {
    if !host.is_private() || !(1..=64).contains(&ports.len()) || ports.contains(&0) {
        return Err(io::Error::other("invalid tenant gateway"));
    }
    let kind = PROG_TYPE_CGROUP_SOCK_ADDR;
    let name = *b"purr_gateway\0\0\0\0";
    install(
        cgroup,
        &connection_code(host, ports),
        kind,
        CGROUP_INET4_CONNECT,
        name,
    )?;
    // The private gateway is IPv4 only. This also prevents IPv4-mapped
    // IPv6 destinations taking a separate route through the connect hook.
    install(cgroup, &answer(0), kind, CGROUP_INET6_CONNECT, name)
}

fn answer(value: i32) -> [Insn; 2] {
    [
        Insn {
            code: 0xb7,
            regs: 0,
            off: 0,
            imm: value,
        },
        Insn {
            code: 0x95,
            regs: 0,
            off: 0,
            imm: 0,
        },
    ]
}

fn connection_code(host: std::net::Ipv4Addr, ports: &[u16]) -> Vec<Insn> {
    // Offsets in the Linux UAPI bpf_sock_addr context, with network
    // byte order for both the address and port. JMP32 compares the low
    // word even if the immediate has its high bit set.
    let load = |off| Insn {
        code: 0x61,
        regs: 0x12,
        off,
        imm: 0,
    };
    let cap = 19 + 3 * ports.len().min(64);
    let mut code = Vec::with_capacity(cap);
    for (off, imm) in [
        (0, libc::AF_INET),
        (4, u32::from(host).to_be() as i32),
        (32, libc::SOCK_STREAM),
        (36, libc::IPPROTO_TCP),
    ] {
        code.push(load(off));
        code.push(Insn {
            code: 0x16,
            regs: 2,
            off: 2,
            imm,
        });
        code.extend(answer(0));
    }
    code.push(load(24));
    for &port in ports {
        code.push(Insn {
            code: 0x56,
            regs: 2,
            off: 2,
            imm: i32::from(port.to_be()),
        });
        code.extend(answer(1));
    }
    code.extend(answer(0));
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the program the way the kernel would for one access, to check its jumps.
    fn verdict(denied: &[(u32, u32)], kind: u32, major: u32, minor: u32) -> u64 {
        execute(&program(denied, None), kind, major, minor)
    }

    fn execute(code: &[Insn], kind: u32, major: u32, minor: u32) -> u64 {
        let ctx = [
            u64::from(kind | 7 << 16),
            u64::from(major),
            u64::from(minor),
        ];
        interpret(code, &ctx)
    }

    fn interpret(code: &[Insn], ctx: &[u64]) -> u64 {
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
                0x16 if r[dst] as u32 == i.imm as u32 => pc += i.off as usize,
                0x56 if r[dst] as u32 != i.imm as u32 => pc += i.off as usize,
                0x55 | 0x16 | 0x56 => {}
                0xb7 => r[dst] = imm,
                0x95 => return r[0],
                other => panic!("unexpected instruction {other:#x}"),
            }
        }
    }

    #[test]
    fn network_order_and_connection_verdicts_agree_with_lean() -> io::Result<()> {
        use std::fmt::Write as _;
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let mut inputs = String::new();
        let mut expected = String::new();
        for gateway in [0x0ab3_0001_u32, 0xc0a8_80fd] {
            let program = connection_code(gateway.into(), &[8443, 65535]);
            for family in [2, 10] {
                for dest in [gateway, gateway ^ 3, gateway.swap_bytes()] {
                    for kind in [1, 2] {
                        for proto in [6, 17] {
                            for port in [0_u16, 1, 8443, 8443_u16.swap_bytes(), 8444, 65535] {
                                let mut ctx = [0; 10];
                                ctx[0] = family;
                                ctx[1] = u64::from(dest.to_be());
                                ctx[6] = u64::from(port.to_be());
                                ctx[8] = kind;
                                ctx[9] = proto;
                                let bit = interpret(&program, &ctx);
                                assert_eq!(
                                    bit,
                                    u64::from(
                                        family == 2
                                            && dest == gateway
                                            && kind == 1
                                            && proto == 6
                                            && matches!(port, 8443 | 65535)
                                    )
                                );
                                let _ = writeln!(
                                    inputs,
                                    "tenant-connect {gateway} 8443 65535 {family} {dest} {kind} {proto} {port}"
                                );
                                let _ = writeln!(expected, "{bit}");
                            }
                        }
                    }
                }
            }
        }
        if let Some(binary) = std::env::var_os("PURR_CONFORM") {
            let mut process = Command::new(binary)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            process
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("missing model input"))?
                .write_all(inputs.as_bytes())?;
            let out = process.wait_with_output()?;
            assert!(out.status.success());
            assert_eq!(out.stdout, expected.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn capability_major_rejects_retained_and_future_minors() {
        let code = program(&[], Some((238, &[7, 12])));
        for minor in [0, 7, 8, 12, 16, 201] {
            assert_eq!(
                execute(&code, 2, 238, minor),
                u64::from(matches!(minor, 7 | 12))
            );
            assert_eq!(execute(&code, 1, 238, minor), 1);
            assert_eq!(execute(&code, 2, 195, minor), 1);
        }
        assert_eq!(execute(&program(&[], Some((238, &[]))), 2, 238, 7), 0);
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
