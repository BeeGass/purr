//! Clean-room `libpmi.so` (PMI-1) and `libpmi2.so` (PMI-2) C ABI shim for Purr.
//!
//! Talks directly over the Unix socket descriptor passed in `PMI_FD` using the exact
//! wire formats spoken by Purr's `purr pmi` server (`crates/node/src/mpi/wire.rs` and
//! `crates/node/src/mpi/server.rs`). When `PMI_FD` is unset, falls back cleanly to
//! singleton mode (`rank = 0`, `size = 1`) backed by an in-process key-value map.
//!
//! Every exported `extern "C"` entrypoint executes inside [`AbortOnPanic`] and
//! `std::panic::catch_unwind` so Rust unwinding can never cross the C ABI boundary.

pub mod pmi1;
pub mod pmi2;

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_int};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::ManuallyDrop;
use std::os::unix::io::{FromRawFd, RawFd};
use std::sync::{Mutex, MutexGuard};

/// Operation succeeded.
pub const PMI_SUCCESS: c_int = 0;
/// Generic failure.
pub const PMI_FAIL: c_int = -1;
/// Library not initialized.
pub const PMI_ERR_INIT: c_int = 1;
/// Out of memory.
pub const PMI_ERR_NOMEM: c_int = 2;
/// Null pointer, negative length, or invalid argument.
pub const PMI_ERR_INVALID_ARG: c_int = 3;
/// Invalid or missing key.
pub const PMI_ERR_INVALID_KEY: c_int = 4;
/// Key length exceeds protocol maximum.
pub const PMI_ERR_INVALID_KEY_LENGTH: c_int = 5;
/// Invalid value (for example, embedded NUL or newline in PMI-1).
pub const PMI_ERR_INVALID_VAL: c_int = 6;
/// Value length exceeds protocol or caller buffer maximum.
pub const PMI_ERR_INVALID_VAL_LENGTH: c_int = 7;
/// Output buffer length is too small.
pub const PMI_ERR_INVALID_LENGTH: c_int = 8;

/// Advertised PMI-1 max KVS name length (matches `purr pmi` `get_maxes`).
pub const PMI_MAX_KVSNAME_LEN: c_int = 256;
/// Advertised PMI-1 max key length (matches `purr pmi` `get_maxes`).
pub const PMI_MAX_KEY_LEN: c_int = 64;
/// Advertised PMI-1 max value length (matches `purr pmi` `get_maxes`).
pub const PMI_MAX_VAL_LEN: c_int = 1024;

/// Maximum KVS name length accepted by Purr's PMI server.
pub(crate) const SERVER_MAX_KVSNAME: usize = 256;
/// Maximum key length accepted by Purr's PMI server.
pub(crate) const SERVER_MAX_KEY: usize = 1024;
/// Maximum value length accepted by Purr's PMI server.
pub(crate) const SERVER_MAX_VALUE: usize = 8192;
/// Width in ASCII bytes of the PMI-2 frame length prefix.
pub(crate) const PMI2_LEN_WIDTH: usize = 6;
/// Maximum PMI-2 message body length accepted while reading replies.
const MAX_WIRE_MSG: usize = 128 << 10;

/// RAII firewall that aborts the process if dropped while still armed.
///
/// Placed in every `extern "C"` entrypoint so an unexpected unwind can never escape
/// across the C ABI boundary.
pub(crate) struct AbortOnPanic {
    armed: bool,
}

impl AbortOnPanic {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { armed: true }
    }

    pub(crate) const fn disarm(&mut self) {
        self.armed = false;
    }

    /// Runs a C ABI body behind [`AbortOnPanic`] and `catch_unwind`.
    pub(crate) fn call(f: impl FnOnce() -> c_int, fallback: c_int) -> c_int {
        let mut guard = Self::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        guard.disarm();
        result.unwrap_or(fallback)
    }
}

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if self.armed {
            std::process::abort();
        }
    }
}

/// Global process-wide PMI state guarded by a `Mutex`.
static GLOBAL_STATE: Mutex<PmiState> = Mutex::new(PmiState::new_uninit());

/// Acquires [`GLOBAL_STATE`], recovering cleanly from mutex poison without panicking.
pub(crate) fn lock_state() -> MutexGuard<'static, PmiState> {
    match GLOBAL_STATE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Active transport backing PMI commands.
#[derive(Debug)]
pub(crate) enum Transport {
    /// Singleton fallback when `PMI_FD` is unset (`rank = 0`, `size = 1`).
    Singleton,
    /// Connected socket descriptor inherited via `PMI_FD` (never closed before `Finalize`).
    Wire {
        /// Borrowed raw file descriptor owned by the launcher / process.
        fd: RawFd,
        /// Unread bytes buffered across calls so coalesced replies are never lost.
        read_buf: Vec<u8>,
    },
}

/// Mutable state for an initialized PMI-1 or PMI-2 session.
#[derive(Debug)]
pub(crate) struct PmiState {
    pub(crate) initialized: bool,
    pub(crate) transport: Transport,
    pub(crate) rank: c_int,
    pub(crate) size: c_int,
    pub(crate) universe_size: c_int,
    pub(crate) appnum: c_int,
    pub(crate) jobid: String,
    pub(crate) kvsname: String,
    pub(crate) kvs: BTreeMap<Vec<u8>, Vec<u8>>,
    pub(crate) node_attrs: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl PmiState {
    /// Creates an uninitialized state suitable for `static` initialization.
    #[must_use]
    pub(crate) const fn new_uninit() -> Self {
        Self {
            initialized: false,
            transport: Transport::Singleton,
            rank: 0,
            size: 1,
            universe_size: 1,
            appnum: 0,
            jobid: String::new(),
            kvsname: String::new(),
            kvs: BTreeMap::new(),
            node_attrs: BTreeMap::new(),
        }
    }

    /// Creates an uninitialized state configured to speak over an explicit raw fd.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_fd(fd: RawFd) -> Self {
        Self {
            initialized: false,
            transport: Transport::Wire {
                fd,
                read_buf: Vec::new(),
            },
            rank: 0,
            size: 1,
            universe_size: 1,
            appnum: -1,
            jobid: String::new(),
            kvsname: String::new(),
            kvs: BTreeMap::new(),
            node_attrs: BTreeMap::new(),
        }
    }

    /// Resets session metadata and configures transport from `PMI_FD`, `PMI_RANK`,
    /// `PMI_SIZE`, and `PMI_JOBID`.
    ///
    /// # Errors
    /// Returns [`PMI_FAIL`] if `PMI_FD` is set to a non-integer or negative descriptor.
    pub(crate) fn configure_from_env(&mut self) -> Result<(), c_int> {
        let fd = match std::env::var("PMI_FD") {
            Ok(raw) if !raw.trim().is_empty() => {
                let parsed: RawFd = raw.trim().parse().map_err(|_| PMI_FAIL)?;
                if parsed < 0 {
                    return Err(PMI_FAIL);
                }
                Some(parsed)
            }
            Ok(_) | Err(_) => None,
        };
        let rank = parse_env_c_int("PMI_RANK", 0);
        let size = parse_env_c_int("PMI_SIZE", 1).max(1);
        let jobid = std::env::var("PMI_JOBID").unwrap_or_else(|_| "0.0".to_owned());

        self.kvs.clear();
        self.node_attrs.clear();
        self.rank = rank;
        self.size = size;
        self.universe_size = size;
        self.appnum = if fd.is_some() { -1 } else { 0 };
        self.jobid.clone_from(&jobid);
        self.kvsname = jobid;
        self.transport = match fd {
            Some(fd) => Transport::Wire {
                fd,
                read_buf: Vec::new(),
            },
            None => Transport::Singleton,
        };
        Ok(())
    }

    /// Returns a singleton job attribute matching Purr's server defaults.
    #[must_use]
    pub(crate) fn singleton_job_attr(&self, key: &[u8]) -> Option<Vec<u8>> {
        match key {
            b"PMI_process_mapping" => Some(b"(vector,(0,1,1))".to_vec()),
            b"universeSize" => Some(self.size.to_string().into_bytes()),
            _ => None,
        }
    }

    /// Writes `bytes` completely to the wire fd if connected.
    ///
    /// # Errors
    /// Returns [`PMI_FAIL`] on I/O errors.
    pub(crate) fn wire_write(&mut self, bytes: &[u8]) -> Result<(), c_int> {
        let Transport::Wire { fd, .. } = &self.transport else {
            return Ok(());
        };
        write_all_fd(*fd, bytes).map_err(|_| PMI_FAIL)
    }

    /// Reads one `\n`-terminated PMI-1 line from the wire fd.
    ///
    /// # Errors
    /// Returns [`PMI_FAIL`] on EOF, oversize lines, or I/O errors.
    pub(crate) fn wire_read_line(&mut self) -> Result<Vec<u8>, c_int> {
        let Transport::Wire { fd, read_buf } = &mut self.transport else {
            return Err(PMI_FAIL);
        };
        let mut scratch = [0_u8; 4096];
        loop {
            if let Some(pos) = read_buf.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = read_buf.drain(..=pos).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            if read_buf.len() > MAX_WIRE_MSG {
                return Err(PMI_FAIL);
            }
            let n = read_some_fd(*fd, &mut scratch).map_err(|_| PMI_FAIL)?;
            if n == 0 {
                return Err(PMI_FAIL);
            }
            if let Some(chunk) = scratch.get(..n) {
                read_buf.extend_from_slice(chunk);
            }
        }
    }

    /// Reads one 6-byte length-prefixed PMI-2 message body from the wire fd.
    ///
    /// # Errors
    /// Returns [`PMI_FAIL`] on EOF, malformed length prefix, oversize body, or I/O errors.
    pub(crate) fn wire_read_pmi2(&mut self) -> Result<Vec<u8>, c_int> {
        let Transport::Wire { fd, read_buf } = &mut self.transport else {
            return Err(PMI_FAIL);
        };
        let mut scratch = [0_u8; 4096];
        while read_buf.len() < PMI2_LEN_WIDTH {
            let n = read_some_fd(*fd, &mut scratch).map_err(|_| PMI_FAIL)?;
            if n == 0 {
                return Err(PMI_FAIL);
            }
            if let Some(chunk) = scratch.get(..n) {
                read_buf.extend_from_slice(chunk);
            }
        }
        let header = read_buf.get(..PMI2_LEN_WIDTH).ok_or(PMI_FAIL)?;
        let header_str = std::str::from_utf8(header).map_err(|_| PMI_FAIL)?;
        let body_len: usize = header_str.trim().parse().map_err(|_| PMI_FAIL)?;
        if body_len > MAX_WIRE_MSG {
            return Err(PMI_FAIL);
        }
        let total = PMI2_LEN_WIDTH.checked_add(body_len).ok_or(PMI_FAIL)?;
        while read_buf.len() < total {
            let n = read_some_fd(*fd, &mut scratch).map_err(|_| PMI_FAIL)?;
            if n == 0 {
                return Err(PMI_FAIL);
            }
            if let Some(chunk) = scratch.get(..n) {
                read_buf.extend_from_slice(chunk);
            }
        }
        let mut frame: Vec<u8> = read_buf.drain(..total).collect();
        Ok(frame.split_off(PMI2_LEN_WIDTH))
    }

    /// Resets session state on finalize without closing the inherited `PMI_FD`.
    pub(crate) fn mark_finalized(&mut self) {
        self.initialized = false;
        self.kvs.clear();
        self.node_attrs.clear();
        self.transport = Transport::Singleton;
    }
}

fn parse_env_c_int(name: &str, default: c_int) -> c_int {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<c_int>().ok())
        .unwrap_or(default)
}

fn write_all_fd(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    // SAFETY: `fd` is a valid open descriptor inherited via `PMI_FD` (or supplied by
    // unit tests). Wrapping in `ManuallyDrop` ensures we never close the caller's fd.
    let mut file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    while !bytes.is_empty() {
        match file.write(bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                bytes = bytes
                    .get(n..)
                    .ok_or_else(|| io::Error::other("short write slice"))?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_some_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `fd` is a valid open descriptor inherited via `PMI_FD` (or supplied by
    // unit tests). Wrapping in `ManuallyDrop` ensures we never close the caller's fd.
    let mut file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    loop {
        match file.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// Validates and copies a C string input pointer into a borrowed byte slice.
///
/// # Safety
/// If non-null, `ptr` must point to a valid NUL-terminated C string.
pub(crate) unsafe fn read_c_bytes<'a>(ptr: *const c_char) -> Result<&'a [u8], c_int> {
    if ptr.is_null() {
        return Err(PMI_ERR_INVALID_ARG);
    }
    // SAFETY: Caller guarantees `ptr` is non-null and NUL-terminated.
    Ok(unsafe { CStr::from_ptr(ptr) }.to_bytes())
}

/// Writes `value` plus a trailing NUL byte into a caller-supplied C buffer.
///
/// # Safety
/// If `buf` is non-null and `buf_len > 0`, `buf` must be writable for `buf_len` bytes.
pub(crate) unsafe fn write_c_str(buf: *mut c_char, buf_len: c_int, value: &[u8]) -> c_int {
    if buf.is_null() || buf_len <= 0 {
        return PMI_ERR_INVALID_ARG;
    }
    let Ok(cap) = usize::try_from(buf_len) else {
        return PMI_ERR_INVALID_ARG;
    };
    if value.contains(&0) {
        return PMI_ERR_INVALID_VAL;
    }
    if value.len() >= cap {
        return PMI_ERR_INVALID_LENGTH;
    }
    // SAFETY: `buf` is non-null, writable for `cap` bytes, and `value.len() + 1 <= cap`.
    unsafe {
        std::ptr::copy_nonoverlapping(value.as_ptr(), buf.cast::<u8>(), value.len());
        *buf.add(value.len()) = 0;
    }
    PMI_SUCCESS
}

/// Writes a `c_int` to an output pointer, returning [`PMI_ERR_INVALID_ARG`] on null.
///
/// # Safety
/// If non-null, `out` must be aligned and writable for one `c_int`.
pub(crate) unsafe fn write_c_int(out: *mut c_int, value: c_int) -> c_int {
    if out.is_null() {
        return PMI_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees non-null `out` is aligned and writable for one `c_int`.
    unsafe {
        *out = value;
    }
    PMI_SUCCESS
}

/// Looks up a named argument value inside parsed `(key, value)` pairs.
pub(crate) fn find_arg<'a>(args: &'a [(Vec<u8>, Vec<u8>)], key: &str) -> Option<&'a [u8]> {
    args.iter()
        .find(|(k, _)| k.as_slice() == key.as_bytes())
        .map(|(_, v)| v.as_slice())
}

/// Parses an ASCII integer reply argument.
pub(crate) fn find_arg_int(args: &[(Vec<u8>, Vec<u8>)], key: &str) -> Option<c_int> {
    std::str::from_utf8(find_arg(args, key)?)
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::thread;

    /// Serializes tests that invoke the global C ABI functions in singleton mode.
    static ABI_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn acquire_abi_lock() -> MutexGuard<'static, ()> {
        match ABI_TEST_LOCK.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    #[test]
    fn cleanroom_libpmi_and_libpmi2_cdylib_built() {
        let _guard = acquire_abi_lock();
        test_null_pointer_args();
        test_singleton_fallback();
        test_pmi1_socketpair_wire();
        test_pmi2_socketpair_wire();
    }

    fn test_null_pointer_args() {
        // SAFETY: Passing null pointers is explicitly tested to return PMI_ERR_INVALID_ARG.
        unsafe {
            assert_eq!(pmi1::PMI_Init(std::ptr::null_mut()), PMI_ERR_INVALID_ARG);
            assert_eq!(
                pmi1::PMI_Initialized(std::ptr::null_mut()),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi1::PMI_Get_size(std::ptr::null_mut()),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi1::PMI_Get_rank(std::ptr::null_mut()),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi1::PMI_Get_universe_size(std::ptr::null_mut()),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi1::PMI_Get_appnum(std::ptr::null_mut()),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi1::PMI_KVS_Get_my_name(std::ptr::null_mut(), 16),
                PMI_ERR_INVALID_ARG
            );
            let mut small = [0 as c_char; 4];
            assert_eq!(
                pmi1::PMI_KVS_Get_my_name(small.as_mut_ptr(), 0),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi1::PMI_KVS_Put(std::ptr::null(), std::ptr::null(), std::ptr::null()),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi1::PMI_KVS_Get(std::ptr::null(), std::ptr::null(), small.as_mut_ptr(), -1),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi2::PMI2_Job_GetId(std::ptr::null_mut(), 16),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi2::PMI2_Job_GetRank(std::ptr::null_mut()),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi2::PMI2_Info_GetSize(std::ptr::null_mut()),
                PMI_ERR_INVALID_ARG
            );
            let mut found: c_int = 0;
            let mut vallen: c_int = 0;
            assert_eq!(
                pmi2::PMI2_Info_GetJobAttr(
                    std::ptr::null(),
                    small.as_mut_ptr(),
                    4,
                    std::ptr::addr_of_mut!(found)
                ),
                PMI_ERR_INVALID_ARG
            );
            assert_eq!(
                pmi2::PMI2_KVS_Get(
                    std::ptr::null(),
                    -1,
                    std::ptr::null(),
                    small.as_mut_ptr(),
                    4,
                    std::ptr::addr_of_mut!(vallen)
                ),
                PMI_ERR_INVALID_ARG
            );
        }
    }

    fn test_singleton_fallback() {
        // SAFETY: Test holds `ABI_TEST_LOCK`; no concurrent threads mutate `PMI_FD`.
        unsafe {
            std::env::remove_var("PMI_FD");
        }
        // SAFETY: All stack buffers and pointers are valid and properly aligned.
        unsafe {
            let mut spawned: c_int = -1;
            let mut initialized: c_int = 0;
            let mut size: c_int = 0;
            let mut rank: c_int = -1;
            let mut univ: c_int = 0;
            let mut appnum: c_int = -1;
            assert_eq!(pmi1::PMI_Init(std::ptr::addr_of_mut!(spawned)), PMI_SUCCESS);
            assert_eq!(spawned, 0);
            assert_eq!(
                pmi1::PMI_Initialized(std::ptr::addr_of_mut!(initialized)),
                PMI_SUCCESS
            );
            assert_eq!(initialized, 1);
            assert_eq!(pmi1::PMI_Get_size(std::ptr::addr_of_mut!(size)), PMI_SUCCESS);
            assert_eq!(pmi1::PMI_Get_rank(std::ptr::addr_of_mut!(rank)), PMI_SUCCESS);
            assert_eq!(
                pmi1::PMI_Get_universe_size(std::ptr::addr_of_mut!(univ)),
                PMI_SUCCESS
            );
            assert_eq!(
                pmi1::PMI_Get_appnum(std::ptr::addr_of_mut!(appnum)),
                PMI_SUCCESS
            );
            assert_eq!((size, rank, univ, appnum), (1, 0, 1, 0));
            let mut kvs = [0 as c_char; 64];
            assert_eq!(
                pmi1::PMI_KVS_Get_my_name(kvs.as_mut_ptr(), 64),
                PMI_SUCCESS
            );
            let key = c"hello";
            let val = c"world 123";
            assert_eq!(
                pmi1::PMI_KVS_Put(kvs.as_ptr(), key.as_ptr(), val.as_ptr()),
                PMI_SUCCESS
            );
            assert_eq!(pmi1::PMI_KVS_Commit(kvs.as_ptr()), PMI_SUCCESS);
            assert_eq!(pmi1::PMI_Barrier(), PMI_SUCCESS);
            let mut out = [0 as c_char; 64];
            assert_eq!(
                pmi1::PMI_KVS_Get(kvs.as_ptr(), key.as_ptr(), out.as_mut_ptr(), 64),
                PMI_SUCCESS
            );
            assert_eq!(CStr::from_ptr(out.as_ptr()).to_bytes(), b"world 123");
            assert_eq!(pmi1::PMI_Finalize(), PMI_SUCCESS);

            assert_eq!(pmi2::PMI2_Initialized(), 0);
            assert_eq!(
                pmi2::PMI2_Init(
                    std::ptr::addr_of_mut!(spawned),
                    std::ptr::addr_of_mut!(size),
                    std::ptr::addr_of_mut!(rank),
                    std::ptr::addr_of_mut!(appnum)
                ),
                PMI_SUCCESS
            );
            assert_eq!(pmi2::PMI2_Initialized(), 1);
            assert_eq!((spawned, size, rank, appnum), (0, 1, 0, 0));
            let k2 = c"k;2";
            let v2 = c"a;;b=c";
            assert_eq!(pmi2::PMI2_KVS_Put(k2.as_ptr(), v2.as_ptr()), PMI_SUCCESS);
            assert_eq!(pmi2::PMI2_KVS_Fence(), PMI_SUCCESS);
            let mut vallen: c_int = 0;
            assert_eq!(
                pmi2::PMI2_KVS_Get(
                    std::ptr::null(),
                    -1,
                    k2.as_ptr(),
                    out.as_mut_ptr(),
                    64,
                    std::ptr::addr_of_mut!(vallen)
                ),
                PMI_SUCCESS
            );
            assert_eq!(CStr::from_ptr(out.as_ptr()).to_bytes(), b"a;;b=c");
            assert_eq!(vallen, 6);
            assert_eq!(pmi2::PMI2_Finalize(), PMI_SUCCESS);
            assert_eq!(pmi2::PMI2_Initialized(), 0);
        }
    }

    fn test_pmi1_socketpair_wire() {
        let pair = UnixStream::pair();
        assert!(pair.is_ok(), "UnixStream::pair failed");
        let Ok((client, mut server)) = pair else {
            return;
        };
        let srv = thread::spawn(move || {
            let mut state = PmiState::with_fd(server.as_raw_fd());
            let expected = [
                (
                    b"cmd=init pmi_version=1 pmi_subversion=1".as_slice(),
                    b"cmd=response_to_init rc=0 pmi_version=1 pmi_subversion=1\n".as_slice(),
                ),
                (
                    b"cmd=get_universe_size",
                    b"cmd=universe_size rc=0 size=4\n",
                ),
                (b"cmd=get_appnum", b"cmd=appnum rc=0 appnum=-1\n"),
                (
                    b"cmd=get_my_kvsname",
                    b"cmd=my_kvsname rc=0 kvsname=9.1\n",
                ),
                (
                    b"cmd=put kvsname=9.1 key=p0 value=a b=c",
                    b"cmd=put_result rc=0\n",
                ),
                (b"cmd=barrier_in", b"cmd=barrier_out rc=0\n"),
                (
                    b"cmd=get kvsname=9.1 key=p1",
                    b"cmd=get_result rc=0 value=from peer\n",
                ),
                (b"cmd=finalize", b"cmd=finalize_ack rc=0\n"),
            ];
            for (want, reply) in expected {
                assert_eq!(state.wire_read_line().as_deref(), Ok(want));
                assert_eq!(server.write_all(reply).ok(), Some(()));
            }
            assert_eq!(
                state.wire_read_line().as_deref(),
                Ok(b"cmd=abort exitcode=7 message=boom now".as_slice())
            );
        });

        let mut cstate = PmiState::with_fd(client.as_raw_fd());
        cstate.rank = 0;
        cstate.size = 4;
        assert_eq!(pmi1::init_state(&mut cstate), PMI_SUCCESS);
        assert_eq!(cstate.universe_size, 4);
        assert_eq!(cstate.appnum, -1);
        assert_eq!(cstate.kvsname, "9.1");
        assert_eq!(
            pmi1::kvs_put_state(&mut cstate, b"9.1", b"p0", b"a b=c"),
            PMI_SUCCESS
        );
        assert_eq!(pmi1::barrier_state(&mut cstate), PMI_SUCCESS);
        assert_eq!(
            pmi1::kvs_get_state(&mut cstate, b"9.1", b"p1"),
            Ok(b"from peer".to_vec())
        );
        assert_eq!(pmi1::finalize_state(&mut cstate), PMI_SUCCESS);
        cstate.transport = Transport::Wire {
            fd: client.as_raw_fd(),
            read_buf: Vec::new(),
        };
        cstate.initialized = true;
        assert_eq!(pmi1::abort_wire(&mut cstate, 7, b"boom now"), PMI_SUCCESS);
        assert!(srv.join().is_ok());
    }

    fn test_pmi2_socketpair_wire() {
        let pair2 = UnixStream::pair();
        assert!(pair2.is_ok(), "UnixStream::pair failed");
        let Ok((client2, mut server2)) = pair2 else {
            return;
        };
        let srv2 = thread::spawn(move || {
            let mut state = PmiState::with_fd(server2.as_raw_fd());
            assert_eq!(
                state.wire_read_line().as_deref(),
                Ok(b"cmd=init pmi_version=2 pmi_subversion=0".as_slice())
            );
            assert_eq!(
                server2
                    .write_all(b"cmd=response_to_init rc=0 pmi_version=2 pmi_subversion=0\n")
                    .ok(),
                Some(())
            );
            let cases: &[(&[u8], &[u8])] = &[
                (
                    b"cmd=fullinit;pmijobid=9.1;pmirank=0;threaded=FALSE;",
                    b"cmd=fullinit-response;rc=0;pmi-version=2;pmi-subversion=0;rank=2;size=4;appnum=-1;debugged=FALSE;pmiverbose=FALSE;",
                ),
                (
                    b"cmd=job-getid;",
                    b"cmd=job-getid-response;rc=0;jobid=9.1;",
                ),
                (
                    b"cmd=info-getjobattr;key=PMI_process_mapping;",
                    b"cmd=info-getjobattr-response;rc=0;found=TRUE;value=(vector,(0,2,2));",
                ),
                (
                    b"cmd=info-putnodeattr;key=shm;value=/dev/shm/x;;y;",
                    b"cmd=info-putnodeattr-response;rc=0;",
                ),
                (
                    b"cmd=info-getnodeattr;key=shm;wait=TRUE;",
                    b"cmd=info-getnodeattr-response;rc=0;found=TRUE;value=/dev/shm/x;;y;",
                ),
                (
                    b"cmd=kvs-put;key=k1;value=v1;;v2;",
                    b"cmd=kvs-put-response;rc=0;",
                ),
                (b"cmd=kvs-fence;", b"cmd=kvs-fence-response;rc=0;"),
                (
                    b"cmd=kvs-get;jobid=9.1;srcid=-1;key=k1;",
                    b"cmd=kvs-get-response;rc=0;found=TRUE;value=v1;;v2;",
                ),
                (b"cmd=finalize;", b"cmd=finalize-response;rc=0;"),
            ];
            for (want, body) in cases {
                assert_eq!(state.wire_read_pmi2().as_deref(), Ok(*want));
                let frame = format!("{:>6}", body.len());
                assert_eq!(server2.write_all(frame.as_bytes()).ok(), Some(()));
                assert_eq!(server2.write_all(body).ok(), Some(()));
            }
            assert_eq!(
                state.wire_read_pmi2().as_deref(),
                Ok(b"cmd=abort;isworld=TRUE;msg=err;;1;".as_slice())
            );
        });

        let mut c2 = PmiState::with_fd(client2.as_raw_fd());
        c2.jobid = "9.1".to_owned();
        assert_eq!(pmi2::init_state(&mut c2), PMI_SUCCESS);
        assert_eq!((c2.rank, c2.size, c2.appnum), (2, 4, -1));
        assert_eq!(pmi2::job_get_id_state(&mut c2), Ok(b"9.1".to_vec()));
        assert_eq!(
            pmi2::info_get_job_attr_state(&mut c2, b"PMI_process_mapping"),
            Ok(Some(b"(vector,(0,2,2))".to_vec()))
        );
        assert_eq!(
            pmi2::info_put_node_attr_state(&mut c2, b"shm", b"/dev/shm/x;y"),
            PMI_SUCCESS
        );
        assert_eq!(
            pmi2::info_get_node_attr_state(&mut c2, b"shm", true),
            Ok(Some(b"/dev/shm/x;y".to_vec()))
        );
        assert_eq!(
            pmi2::kvs_put_state(&mut c2, b"k1", b"v1;v2"),
            PMI_SUCCESS
        );
        assert_eq!(pmi2::kvs_fence_state(&mut c2), PMI_SUCCESS);
        assert_eq!(
            pmi2::kvs_get_state(&mut c2, None, -1, b"k1"),
            Ok(Some(b"v1;v2".to_vec()))
        );
        assert_eq!(pmi2::finalize_state(&mut c2), PMI_SUCCESS);
        c2.transport = Transport::Wire {
            fd: client2.as_raw_fd(),
            read_buf: Vec::new(),
        };
        c2.initialized = true;
        assert_eq!(pmi2::abort_wire(&mut c2, 1, b"err;1"), PMI_SUCCESS);
        assert!(srv2.join().is_ok());
    }
}
