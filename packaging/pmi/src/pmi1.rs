//! Clean-room PMI-1 C ABI implementation matching Purr's `purr pmi` line protocol.

use std::ffi::{c_char, c_int};

use crate::{
    AbortOnPanic, PMI_ERR_INIT, PMI_ERR_INVALID_ARG, PMI_ERR_INVALID_KEY,
    PMI_ERR_INVALID_KEY_LENGTH, PMI_ERR_INVALID_VAL, PMI_ERR_INVALID_VAL_LENGTH, PMI_FAIL,
    PMI_MAX_KEY_LEN, PMI_MAX_KVSNAME_LEN, PMI_MAX_VAL_LEN, PMI_SUCCESS, PmiState, SERVER_MAX_KEY,
    SERVER_MAX_KVSNAME, SERVER_MAX_VALUE, Transport, find_arg, find_arg_int, lock_state,
    read_c_bytes, write_c_int, write_c_str,
};

pub(crate) type WireArgs = Vec<(Vec<u8>, Vec<u8>)>;
pub(crate) type WireReply = (Vec<u8>, WireArgs);

/// Parses a PMI-1 reply line (`cmd=NAME key=value ...`), keeping spaces in `value`, `msg`,
/// and `message` (matching `crates/node/src/mpi/wire.rs`).
pub(crate) fn parse_reply(line: &[u8]) -> Option<WireReply> {
    let mut name = Vec::new();
    let mut args = Vec::new();
    let mut rest = line;
    loop {
        while let Some((b' ', after)) = rest.split_first() {
            rest = after;
        }
        if rest.is_empty() {
            break;
        }
        let stop = rest
            .iter()
            .position(|&b| b == b' ' || b == b'=')
            .unwrap_or(rest.len());
        let (key, after) = rest.split_at(stop);
        let (value, next) = match after.split_first() {
            Some((b'=', tail)) => {
                let whole = matches!(key, b"value" | b"message" | b"msg");
                let end = tail
                    .iter()
                    .position(|&b| b == b' ')
                    .filter(|_| !whole)
                    .unwrap_or(tail.len());
                tail.split_at(end)
            }
            _ => (&[][..], after),
        };
        rest = next;
        if key == b"cmd" {
            name = value.to_vec();
        } else {
            args.push((key.to_vec(), value.to_vec()));
        }
    }
    (!name.is_empty()).then_some((name, args))
}

/// Sends a PMI-1 line and verifies the reply command name and `rc=0`.
fn roundtrip(state: &mut PmiState, cmd: &[u8], expected_reply: &[u8]) -> Result<WireArgs, c_int> {
    state.wire_write(cmd)?;
    let line = state.wire_read_line()?;
    let (name, args) = parse_reply(&line).ok_or(PMI_FAIL)?;
    if name.as_slice() != expected_reply {
        return Err(PMI_FAIL);
    }
    match find_arg_int(&args, "rc") {
        Some(0) => Ok(args),
        _ => Err(PMI_FAIL),
    }
}

/// Initializes a PMI-1 session on `state`.
pub(crate) fn init_state(state: &mut PmiState) -> c_int {
    if matches!(state.transport, Transport::Singleton) {
        state.initialized = true;
        return PMI_SUCCESS;
    }
    if roundtrip(
        state,
        b"cmd=init pmi_version=1 pmi_subversion=1\n",
        b"response_to_init",
    )
    .is_err()
    {
        return PMI_FAIL;
    }
    if let Ok(uargs) = roundtrip(state, b"cmd=get_universe_size\n", b"universe_size")
        && let Some(univ) = find_arg_int(&uargs, "size")
    {
        state.universe_size = univ;
    }
    if let Ok(aargs) = roundtrip(state, b"cmd=get_appnum\n", b"appnum")
        && let Some(appnum) = find_arg_int(&aargs, "appnum")
    {
        state.appnum = appnum;
    }
    if let Ok(kargs) = roundtrip(state, b"cmd=get_my_kvsname\n", b"my_kvsname")
        && let Some(kvs) = find_arg(&kargs, "kvsname")
    {
        state.kvsname = String::from_utf8_lossy(kvs).into_owned();
    }
    state.initialized = true;
    PMI_SUCCESS
}

/// Finalizes a PMI-1 session on `state`.
pub(crate) fn finalize_state(state: &mut PmiState) -> c_int {
    if !state.initialized {
        return PMI_ERR_INIT;
    }
    let rc = if matches!(state.transport, Transport::Wire { .. }) {
        match roundtrip(state, b"cmd=finalize\n", b"finalize_ack") {
            Ok(_) => PMI_SUCCESS,
            Err(code) => code,
        }
    } else {
        PMI_SUCCESS
    };
    state.mark_finalized();
    rc
}

/// Performs a PMI-1 barrier on `state`.
pub(crate) fn barrier_state(state: &mut PmiState) -> c_int {
    if !state.initialized {
        return PMI_ERR_INIT;
    }
    if matches!(state.transport, Transport::Singleton) {
        return PMI_SUCCESS;
    }
    match roundtrip(state, b"cmd=barrier_in\n", b"barrier_out") {
        Ok(_) => PMI_SUCCESS,
        Err(code) => code,
    }
}

/// Validates a PMI-1 token (kvsname or key) that cannot contain whitespace or newlines.
fn validate_token(
    token: &[u8],
    max_len: usize,
    empty_err: c_int,
    len_err: c_int,
) -> Result<(), c_int> {
    if token.is_empty() {
        return Err(empty_err);
    }
    if token.len() > max_len {
        return Err(len_err);
    }
    if token.iter().any(|&b| b == b' ' || b == b'\n' || b == b'\r') {
        return Err(PMI_ERR_INVALID_ARG);
    }
    Ok(())
}

/// Puts a `(key, value)` pair into the KVS on `state`.
pub(crate) fn kvs_put_state(
    state: &mut PmiState,
    kvsname: &[u8],
    key: &[u8],
    value: &[u8],
) -> c_int {
    if !state.initialized {
        return PMI_ERR_INIT;
    }
    if let Err(code) = validate_token(
        kvsname,
        SERVER_MAX_KVSNAME,
        PMI_ERR_INVALID_ARG,
        PMI_ERR_INVALID_ARG,
    ) {
        return code;
    }
    if let Err(code) = validate_token(
        key,
        SERVER_MAX_KEY,
        PMI_ERR_INVALID_KEY,
        PMI_ERR_INVALID_KEY_LENGTH,
    ) {
        return code;
    }
    if value.len() > SERVER_MAX_VALUE {
        return PMI_ERR_INVALID_VAL_LENGTH;
    }
    if value.iter().any(|&b| b == b'\n' || b == b'\r') {
        return PMI_ERR_INVALID_VAL;
    }
    if matches!(state.transport, Transport::Singleton) {
        state.kvs.insert(key.to_vec(), value.to_vec());
        return PMI_SUCCESS;
    }
    let mut cmd = Vec::with_capacity((32 + kvsname.len() + key.len() + value.len()).min(128 << 10));
    cmd.extend_from_slice(b"cmd=put kvsname=");
    cmd.extend_from_slice(kvsname);
    cmd.extend_from_slice(b" key=");
    cmd.extend_from_slice(key);
    cmd.extend_from_slice(b" value=");
    cmd.extend_from_slice(value);
    cmd.push(b'\n');
    match roundtrip(state, &cmd, b"put_result") {
        Ok(_) => PMI_SUCCESS,
        Err(code) => code,
    }
}

/// Gets a value by `key` from the KVS on `state`.
///
/// # Errors
/// Returns a negative or positive PMI error code if uninitialized, malformed, missing, or I/O fails.
pub(crate) fn kvs_get_state(
    state: &mut PmiState,
    kvsname: &[u8],
    key: &[u8],
) -> Result<Vec<u8>, c_int> {
    if !state.initialized {
        return Err(PMI_ERR_INIT);
    }
    validate_token(
        kvsname,
        SERVER_MAX_KVSNAME,
        PMI_ERR_INVALID_ARG,
        PMI_ERR_INVALID_ARG,
    )?;
    validate_token(
        key,
        SERVER_MAX_KEY,
        PMI_ERR_INVALID_KEY,
        PMI_ERR_INVALID_KEY_LENGTH,
    )?;
    if matches!(state.transport, Transport::Singleton) {
        return state
            .singleton_job_attr(key)
            .or_else(|| state.kvs.get(key).cloned())
            .ok_or(PMI_ERR_INVALID_KEY);
    }
    let mut cmd = Vec::with_capacity((24 + kvsname.len() + key.len()).min(128 << 10));
    cmd.extend_from_slice(b"cmd=get kvsname=");
    cmd.extend_from_slice(kvsname);
    cmd.extend_from_slice(b" key=");
    cmd.extend_from_slice(key);
    cmd.push(b'\n');
    let args = roundtrip(state, &cmd, b"get_result")?;
    find_arg(&args, "value")
        .map(<[u8]>::to_vec)
        .ok_or(PMI_ERR_INVALID_KEY)
}

/// Writes the PMI-1 `abort` wire command without terminating the current process.
pub(crate) fn abort_wire(state: &mut PmiState, exit_code: c_int, message: &[u8]) -> c_int {
    if matches!(state.transport, Transport::Singleton) {
        return PMI_SUCCESS;
    }
    let code_str = exit_code.to_string();
    let mut cmd = Vec::with_capacity((32 + code_str.len() + message.len()).min(128 << 10));
    cmd.extend_from_slice(b"cmd=abort exitcode=");
    cmd.extend_from_slice(code_str.as_bytes());
    cmd.extend_from_slice(b" message=");
    cmd.extend(
        message
            .iter()
            .map(|&b| if b == b'\n' || b == b'\r' { b' ' } else { b }),
    );
    cmd.push(b'\n');
    match state.wire_write(&cmd) {
        Ok(()) => PMI_SUCCESS,
        Err(code) => code,
    }
}

/// Initializes PMI-1.
///
/// # Safety
/// `spawned` must be a valid aligned writable pointer to `c_int` (or null, which returns
/// [`PMI_ERR_INVALID_ARG`]).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Init(spawned: *mut c_int) -> c_int {
    AbortOnPanic::call(
        || {
            if spawned.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            let mut state = lock_state();
            if state.initialized {
                // SAFETY: `spawned` was verified non-null above.
                return unsafe { write_c_int(spawned, 0) };
            }
            if let Err(code) = state.configure_from_env() {
                return code;
            }
            let rc = init_state(&mut state);
            if rc != PMI_SUCCESS {
                return rc;
            }
            // SAFETY: `spawned` was verified non-null above.
            unsafe { write_c_int(spawned, 0) }
        },
        PMI_FAIL,
    )
}

/// Reports whether PMI-1 has been initialized (`1`) or not (`0`).
///
/// # Safety
/// `initialized` must be a valid aligned writable pointer to `c_int` (or null, which
/// returns [`PMI_ERR_INVALID_ARG`]).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Initialized(initialized: *mut c_int) -> c_int {
    AbortOnPanic::call(
        || {
            let value = c_int::from(lock_state().initialized);
            // SAFETY: `write_c_int` checks for null before dereferencing.
            unsafe { write_c_int(initialized, value) }
        },
        PMI_FAIL,
    )
}

/// Finalizes PMI-1.
///
/// # Safety
/// Caller must obey the standard PMI-1 lifecycle (called from initialized state).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Finalize() -> c_int {
    AbortOnPanic::call(|| finalize_state(&mut lock_state()), PMI_FAIL)
}

/// Returns the number of ranks in the PMI job.
///
/// # Safety
/// `size` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Get_size(size: *mut c_int) -> c_int {
    AbortOnPanic::call(
        || {
            if size.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            let state = lock_state();
            if !state.initialized {
                return PMI_ERR_INIT;
            }
            // SAFETY: `size` was verified non-null above.
            unsafe { write_c_int(size, state.size) }
        },
        PMI_FAIL,
    )
}

/// Returns this process's rank in the PMI job.
///
/// # Safety
/// `rank` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Get_rank(rank: *mut c_int) -> c_int {
    AbortOnPanic::call(
        || {
            if rank.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            let state = lock_state();
            if !state.initialized {
                return PMI_ERR_INIT;
            }
            // SAFETY: `rank` was verified non-null above.
            unsafe { write_c_int(rank, state.rank) }
        },
        PMI_FAIL,
    )
}

/// Returns the universe size of the PMI job.
///
/// # Safety
/// `size` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Get_universe_size(size: *mut c_int) -> c_int {
    AbortOnPanic::call(
        || {
            if size.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            let state = lock_state();
            if !state.initialized {
                return PMI_ERR_INIT;
            }
            // SAFETY: `size` was verified non-null above.
            unsafe { write_c_int(size, state.universe_size) }
        },
        PMI_FAIL,
    )
}

/// Returns the application number of this process.
///
/// # Safety
/// `appnum` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Get_appnum(appnum: *mut c_int) -> c_int {
    AbortOnPanic::call(
        || {
            if appnum.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            let state = lock_state();
            if !state.initialized {
                return PMI_ERR_INIT;
            }
            // SAFETY: `appnum` was verified non-null above.
            unsafe { write_c_int(appnum, state.appnum) }
        },
        PMI_FAIL,
    )
}

/// Synchronizes all ranks and commits pending KVS writes across nodes.
///
/// # Safety
/// Caller must obey the standard PMI-1 lifecycle.
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Barrier() -> c_int {
    AbortOnPanic::call(|| barrier_state(&mut lock_state()), PMI_FAIL)
}

/// Aborts the PMI job with `exit_code` and optional diagnostic message `error_msg`.
///
/// # Safety
/// If non-null, `error_msg` must point to a valid NUL-terminated C string.
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_Abort(exit_code: c_int, error_msg: *const c_char) -> c_int {
    AbortOnPanic::call(
        || {
            let msg = if error_msg.is_null() {
                &[][..]
            } else {
                // SAFETY: Caller guarantees non-null `error_msg` is NUL-terminated.
                match unsafe { read_c_bytes(error_msg) } {
                    Ok(bytes) => bytes,
                    Err(code) => return code,
                }
            };
            let _abort_rc = abort_wire(&mut lock_state(), exit_code, msg);
            std::process::exit(exit_code);
        },
        PMI_FAIL,
    )
}

/// Copies the process's KVS name into `kvsname`.
///
/// # Safety
/// If `kvsname` is non-null and `length > 0`, it must be writable for `length` bytes.
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_KVS_Get_my_name(kvsname: *mut c_char, length: c_int) -> c_int {
    AbortOnPanic::call(
        || {
            if kvsname.is_null() || length <= 0 {
                return PMI_ERR_INVALID_ARG;
            }
            let state = lock_state();
            if !state.initialized {
                return PMI_ERR_INIT;
            }
            // SAFETY: `write_c_str` validates non-null, length > 0, and buffer capacity.
            unsafe { write_c_str(kvsname, length, state.kvsname.as_bytes()) }
        },
        PMI_FAIL,
    )
}

/// Returns the maximum KVS name length supported by PMI-1.
///
/// # Safety
/// `length` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_KVS_Get_name_length_max(length: *mut c_int) -> c_int {
    AbortOnPanic::call(
        // SAFETY: `write_c_int` checks for null before dereferencing.
        || unsafe { write_c_int(length, PMI_MAX_KVSNAME_LEN) },
        PMI_FAIL,
    )
}

/// Returns the maximum key length advertised by PMI-1.
///
/// # Safety
/// `length` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_KVS_Get_key_length_max(length: *mut c_int) -> c_int {
    AbortOnPanic::call(
        // SAFETY: `write_c_int` checks for null before dereferencing.
        || unsafe { write_c_int(length, PMI_MAX_KEY_LEN) },
        PMI_FAIL,
    )
}

/// Returns the maximum value length advertised by PMI-1.
///
/// # Safety
/// `length` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_KVS_Get_value_length_max(length: *mut c_int) -> c_int {
    AbortOnPanic::call(
        // SAFETY: `write_c_int` checks for null before dereferencing.
        || unsafe { write_c_int(length, PMI_MAX_VAL_LEN) },
        PMI_FAIL,
    )
}

/// Inserts a `(key, value)` entry into the named KVS.
///
/// # Safety
/// If non-null, `kvsname`, `key`, and `value` must be valid NUL-terminated C strings.
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_KVS_Put(
    kvsname: *const c_char,
    key: *const c_char,
    value: *const c_char,
) -> c_int {
    AbortOnPanic::call(
        || {
            // SAFETY: `read_c_bytes` validates non-null before converting via `CStr::from_ptr`.
            let (kvsname, key, value) = unsafe {
                match (
                    read_c_bytes(kvsname),
                    read_c_bytes(key),
                    read_c_bytes(value),
                ) {
                    (Ok(k), Ok(key), Ok(v)) => (k, key, v),
                    _ => return PMI_ERR_INVALID_ARG,
                }
            };
            kvs_put_state(&mut lock_state(), kvsname, key, value)
        },
        PMI_FAIL,
    )
}

/// Commits pending KVS puts. Purr's `purr pmi` server stages puts immediately and
/// synchronizes them on [`PMI_Barrier`], so commit validates state and arguments.
///
/// # Safety
/// If non-null, `kvsname` must be a valid NUL-terminated C string.
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_KVS_Commit(kvsname: *const c_char) -> c_int {
    AbortOnPanic::call(
        || {
            // SAFETY: `read_c_bytes` checks null before converting via `CStr::from_ptr`.
            let Ok(kvsname) = (unsafe { read_c_bytes(kvsname) }) else {
                return PMI_ERR_INVALID_ARG;
            };
            if kvsname.is_empty() {
                return PMI_ERR_INVALID_ARG;
            }
            if !lock_state().initialized {
                return PMI_ERR_INIT;
            }
            PMI_SUCCESS
        },
        PMI_FAIL,
    )
}

/// Looks up `key` inside `kvsname` and copies the value into `value[..length]`.
///
/// # Safety
/// If non-null, `kvsname` and `key` must be valid NUL-terminated C strings. If `value`
/// is non-null and `length > 0`, it must be writable for `length` bytes.
// SAFETY: Exported C ABI symbol required by the standard PMI-1 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI_KVS_Get(
    kvsname: *const c_char,
    key: *const c_char,
    value: *mut c_char,
    length: c_int,
) -> c_int {
    AbortOnPanic::call(
        || {
            if value.is_null() || length <= 0 {
                return PMI_ERR_INVALID_ARG;
            }
            // SAFETY: `read_c_bytes` checks null before converting via `CStr::from_ptr`.
            let (kvsname, key) = unsafe {
                match (read_c_bytes(kvsname), read_c_bytes(key)) {
                    (Ok(k), Ok(key)) => (k, key),
                    _ => return PMI_ERR_INVALID_ARG,
                }
            };
            let found = match kvs_get_state(&mut lock_state(), kvsname, key) {
                Ok(bytes) => bytes,
                Err(code) => return code,
            };
            // SAFETY: `write_c_str` validates buffer pointer, length > 0, and capacity.
            unsafe { write_c_str(value, length, &found) }
        },
        PMI_FAIL,
    )
}
