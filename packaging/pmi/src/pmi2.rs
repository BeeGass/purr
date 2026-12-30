//! Clean-room PMI-2 C ABI implementation matching Purr's `purr pmi` framed protocol.

use std::ffi::{c_char, c_int};

use crate::{
    AbortOnPanic, PMI_ERR_INIT, PMI_ERR_INVALID_ARG, PMI_ERR_INVALID_KEY,
    PMI_ERR_INVALID_KEY_LENGTH, PMI_ERR_INVALID_VAL_LENGTH, PMI_FAIL, PMI_SUCCESS, PMI2_LEN_WIDTH,
    PmiState, SERVER_MAX_KEY, SERVER_MAX_VALUE, Transport, find_arg, find_arg_int, lock_state,
    pmi1, read_c_bytes, write_c_int, write_c_str,
};

/// Encodes a PMI-2 length-prefixed command with `;;` escaping for semicolons in values.
pub(crate) fn encode_cmd(name: &str, args: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::with_capacity(64);
    body.extend_from_slice(b"cmd=");
    body.extend_from_slice(name.as_bytes());
    body.push(b';');
    for (key, value) in args {
        body.extend_from_slice(key.as_bytes());
        body.push(b'=');
        for &byte in *value {
            if byte == b';' {
                body.push(b';');
            }
            body.push(byte);
        }
        body.push(b';');
    }
    let header = format!("{:>PMI2_LEN_WIDTH$}", body.len());
    let mut out = Vec::with_capacity((PMI2_LEN_WIDTH + body.len()).min(256 << 10));
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(&body);
    out
}

use crate::pmi1::{WireArgs, WireReply};

/// Parses a PMI-2 reply body (`cmd=NAME;key=value;...;`), unescaping `;;` into `;`.
pub(crate) fn parse_reply(body: &[u8]) -> Option<WireReply> {
    let mut name = Vec::new();
    let mut args = Vec::new();
    let mut item = Vec::new();
    let mut iter = body.iter().copied().peekable();
    while let Some(byte) = iter.next() {
        if byte != b';' {
            item.push(byte);
        } else if iter.next_if_eq(&b';').is_some() {
            item.push(b';');
        } else {
            push_pair(&mut name, &mut args, &std::mem::take(&mut item));
        }
    }
    if !item.is_empty() {
        push_pair(&mut name, &mut args, &item);
    }
    (!name.is_empty()).then_some((name, args))
}

fn push_pair(name: &mut Vec<u8>, args: &mut Vec<(Vec<u8>, Vec<u8>)>, item: &[u8]) {
    let (key, value) = match item.iter().position(|&b| b == b'=') {
        Some(idx) => {
            let (k, rest) = item.split_at(idx);
            (k, rest.get(1..).unwrap_or_default())
        }
        None => (item, &[][..]),
    };
    if key == b"cmd" && name.is_empty() {
        name.extend_from_slice(value);
    } else {
        args.push((key.to_vec(), value.to_vec()));
    }
}

/// Sends a framed PMI-2 command and verifies the response command name and `rc=0`.
fn roundtrip(
    state: &mut PmiState,
    cmd: &str,
    args: &[(&str, &[u8])],
    expected_reply: &str,
) -> Result<WireArgs, c_int> {
    let frame = encode_cmd(cmd, args);
    state.wire_write(&frame)?;
    let body = state.wire_read_pmi2()?;
    let (name, reply_args) = parse_reply(&body).ok_or(PMI_FAIL)?;
    if name.as_slice() != expected_reply.as_bytes() {
        return Err(PMI_FAIL);
    }
    match find_arg_int(&reply_args, "rc") {
        Some(0) => Ok(reply_args),
        _ => Err(PMI_FAIL),
    }
}

/// Initializes a PMI-2 session on `state` (initial line handshake followed by `fullinit`).
pub(crate) fn init_state(state: &mut PmiState) -> c_int {
    if matches!(state.transport, Transport::Singleton) {
        state.initialized = true;
        return PMI_SUCCESS;
    }
    if state
        .wire_write(b"cmd=init pmi_version=2 pmi_subversion=0\n")
        .is_err()
    {
        return PMI_FAIL;
    }
    let Ok(line) = state.wire_read_line() else {
        return PMI_FAIL;
    };
    let Some((name, init_args)) = pmi1::parse_reply(&line) else {
        return PMI_FAIL;
    };
    if name.as_slice() != b"response_to_init" || find_arg_int(&init_args, "rc") != Some(0) {
        return PMI_FAIL;
    }
    let jobid = state.jobid.clone();
    let rank_str = state.rank.to_string();
    let Ok(full) = roundtrip(
        state,
        "fullinit",
        &[
            ("pmijobid", jobid.as_bytes()),
            ("pmirank", rank_str.as_bytes()),
            ("threaded", b"FALSE"),
        ],
        "fullinit-response",
    ) else {
        return PMI_FAIL;
    };
    if let Some(rank) = find_arg_int(&full, "rank") {
        state.rank = rank;
    }
    if let Some(size) = find_arg_int(&full, "size") {
        state.size = size;
        state.universe_size = size;
    }
    if let Some(appnum) = find_arg_int(&full, "appnum") {
        state.appnum = appnum;
    }
    state.initialized = true;
    PMI_SUCCESS
}

/// Finalizes a PMI-2 session on `state`.
pub(crate) fn finalize_state(state: &mut PmiState) -> c_int {
    if !state.initialized {
        return PMI_ERR_INIT;
    }
    let rc = if matches!(state.transport, Transport::Wire { .. }) {
        match roundtrip(state, "finalize", &[], "finalize-response") {
            Ok(_) => PMI_SUCCESS,
            Err(code) => code,
        }
    } else {
        PMI_SUCCESS
    };
    state.mark_finalized();
    rc
}

/// Queries the PMI-2 job identifier.
///
/// # Errors
/// Returns a PMI error code if uninitialized or the wire exchange fails.
pub(crate) fn job_get_id_state(state: &mut PmiState) -> Result<Vec<u8>, c_int> {
    if !state.initialized {
        return Err(PMI_ERR_INIT);
    }
    if matches!(state.transport, Transport::Singleton) {
        return Ok(state.jobid.as_bytes().to_vec());
    }
    let args = roundtrip(state, "job-getid", &[], "job-getid-response")?;
    let id = find_arg(&args, "jobid").ok_or(PMI_FAIL)?;
    state.jobid = String::from_utf8_lossy(id).into_owned();
    Ok(id.to_vec())
}

/// Queries a job attribute (`Ok(None)` when `found=FALSE`).
///
/// # Errors
/// Returns a PMI error code if uninitialized, key is empty/oversize, or the wire exchange fails.
pub(crate) fn info_get_job_attr_state(
    state: &mut PmiState,
    key: &[u8],
) -> Result<Option<Vec<u8>>, c_int> {
    if !state.initialized {
        return Err(PMI_ERR_INIT);
    }
    if key.is_empty() {
        return Err(PMI_ERR_INVALID_KEY);
    }
    if key.len() > SERVER_MAX_KEY {
        return Err(PMI_ERR_INVALID_KEY_LENGTH);
    }
    if matches!(state.transport, Transport::Singleton) {
        return Ok(state.singleton_job_attr(key));
    }
    let args = roundtrip(
        state,
        "info-getjobattr",
        &[("key", key)],
        "info-getjobattr-response",
    )?;
    if find_arg(&args, "found") == Some(b"TRUE") {
        Ok(find_arg(&args, "value").map(<[u8]>::to_vec))
    } else {
        Ok(None)
    }
}

/// Stores a node-local attribute shared among tasks on the same node.
pub(crate) fn info_put_node_attr_state(state: &mut PmiState, key: &[u8], value: &[u8]) -> c_int {
    if !state.initialized {
        return PMI_ERR_INIT;
    }
    if key.is_empty() {
        return PMI_ERR_INVALID_KEY;
    }
    if key.len() > SERVER_MAX_KEY {
        return PMI_ERR_INVALID_KEY_LENGTH;
    }
    if value.len() > SERVER_MAX_VALUE {
        return PMI_ERR_INVALID_VAL_LENGTH;
    }
    if matches!(state.transport, Transport::Singleton) {
        state.node_attrs.insert(key.to_vec(), value.to_vec());
        return PMI_SUCCESS;
    }
    match roundtrip(
        state,
        "info-putnodeattr",
        &[("key", key), ("value", value)],
        "info-putnodeattr-response",
    ) {
        Ok(_) => PMI_SUCCESS,
        Err(code) => code,
    }
}

/// Fetches a node-local attribute, optionally blocking until another local rank puts it.
///
/// # Errors
/// Returns a PMI error code if uninitialized, key is invalid, or the wire exchange fails.
pub(crate) fn info_get_node_attr_state(
    state: &mut PmiState,
    key: &[u8],
    wait_for: bool,
) -> Result<Option<Vec<u8>>, c_int> {
    if !state.initialized {
        return Err(PMI_ERR_INIT);
    }
    if key.is_empty() {
        return Err(PMI_ERR_INVALID_KEY);
    }
    if key.len() > SERVER_MAX_KEY {
        return Err(PMI_ERR_INVALID_KEY_LENGTH);
    }
    if matches!(state.transport, Transport::Singleton) {
        return Ok(state.node_attrs.get(key).cloned());
    }
    let wait_val: &[u8] = if wait_for { b"TRUE" } else { b"FALSE" };
    let args = roundtrip(
        state,
        "info-getnodeattr",
        &[("key", key), ("wait", wait_val)],
        "info-getnodeattr-response",
    )?;
    if find_arg(&args, "found") == Some(b"TRUE") {
        Ok(find_arg(&args, "value").map(<[u8]>::to_vec))
    } else {
        Ok(None)
    }
}

/// Stages a `(key, value)` entry in the PMI-2 KVS.
pub(crate) fn kvs_put_state(state: &mut PmiState, key: &[u8], value: &[u8]) -> c_int {
    if !state.initialized {
        return PMI_ERR_INIT;
    }
    if key.is_empty() {
        return PMI_ERR_INVALID_KEY;
    }
    if key.len() > SERVER_MAX_KEY {
        return PMI_ERR_INVALID_KEY_LENGTH;
    }
    if value.len() > SERVER_MAX_VALUE {
        return PMI_ERR_INVALID_VAL_LENGTH;
    }
    if matches!(state.transport, Transport::Singleton) {
        state.kvs.insert(key.to_vec(), value.to_vec());
        return PMI_SUCCESS;
    }
    match roundtrip(
        state,
        "kvs-put",
        &[("key", key), ("value", value)],
        "kvs-put-response",
    ) {
        Ok(_) => PMI_SUCCESS,
        Err(code) => code,
    }
}

/// Synchronizes all ranks and distributes pending KVS puts across all nodes.
pub(crate) fn kvs_fence_state(state: &mut PmiState) -> c_int {
    if !state.initialized {
        return PMI_ERR_INIT;
    }
    if matches!(state.transport, Transport::Singleton) {
        return PMI_SUCCESS;
    }
    match roundtrip(state, "kvs-fence", &[], "kvs-fence-response") {
        Ok(_) => PMI_SUCCESS,
        Err(code) => code,
    }
}

/// Looks up a key in the PMI-2 KVS (`Ok(None)` when `found=FALSE`).
///
/// # Errors
/// Returns a PMI error code if uninitialized, key is invalid, or the wire exchange fails.
pub(crate) fn kvs_get_state(
    state: &mut PmiState,
    jobid: Option<&[u8]>,
    src_pmi_id: c_int,
    key: &[u8],
) -> Result<Option<Vec<u8>>, c_int> {
    if !state.initialized {
        return Err(PMI_ERR_INIT);
    }
    if key.is_empty() {
        return Err(PMI_ERR_INVALID_KEY);
    }
    if key.len() > SERVER_MAX_KEY {
        return Err(PMI_ERR_INVALID_KEY_LENGTH);
    }
    if matches!(state.transport, Transport::Singleton) {
        return Ok(state
            .singleton_job_attr(key)
            .or_else(|| state.kvs.get(key).cloned()));
    }
    let job_bytes = match jobid {
        Some(j) if !j.is_empty() => j.to_vec(),
        _ => state.jobid.as_bytes().to_vec(),
    };
    let src_str = src_pmi_id.to_string();
    let args = roundtrip(
        state,
        "kvs-get",
        &[
            ("jobid", job_bytes.as_slice()),
            ("srcid", src_str.as_bytes()),
            ("key", key),
        ],
        "kvs-get-response",
    )?;
    if find_arg(&args, "found") == Some(b"TRUE") {
        Ok(find_arg(&args, "value").map(<[u8]>::to_vec))
    } else {
        Ok(None)
    }
}

/// Writes a framed PMI-2 `abort` command without terminating the current process.
pub(crate) fn abort_wire(state: &mut PmiState, flag: c_int, msg: &[u8]) -> c_int {
    if matches!(state.transport, Transport::Singleton) {
        return PMI_SUCCESS;
    }
    let is_world: &[u8] = if flag != 0 { b"TRUE" } else { b"FALSE" };
    let frame = encode_cmd("abort", &[("isworld", is_world), ("msg", msg)]);
    match state.wire_write(&frame) {
        Ok(()) => PMI_SUCCESS,
        Err(code) => code,
    }
}

/// Initializes PMI-2. Any non-null output pointer receives its resolved value.
///
/// # Safety
/// Every non-null pointer among `spawned`, `size`, `rank`, and `appnum` must be valid,
/// aligned, and writable for one `c_int`.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Init(
    spawned: *mut c_int,
    size: *mut c_int,
    rank: *mut c_int,
    appnum: *mut c_int,
) -> c_int {
    AbortOnPanic::call(
        || {
            let mut state = lock_state();
            if !state.initialized {
                if let Err(code) = state.configure_from_env() {
                    return code;
                }
                let rc = init_state(&mut state);
                if rc != PMI_SUCCESS {
                    return rc;
                }
            }
            for (ptr, val) in [
                (spawned, 0),
                (size, state.size),
                (rank, state.rank),
                (appnum, state.appnum),
            ] {
                if !ptr.is_null() {
                    // SAFETY: Caller guarantees non-null output pointer is writable and aligned.
                    let rc = unsafe { write_c_int(ptr, val) };
                    if rc != PMI_SUCCESS {
                        return rc;
                    }
                }
            }
            PMI_SUCCESS
        },
        PMI_FAIL,
    )
}

/// Returns `1` if PMI-2 is initialized, otherwise `0`.
///
/// # Safety
/// Safe to call at any time from C.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Initialized() -> c_int {
    AbortOnPanic::call(|| c_int::from(lock_state().initialized), 0)
}

/// Finalizes PMI-2.
///
/// # Safety
/// Caller must obey the standard PMI-2 lifecycle.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Finalize() -> c_int {
    AbortOnPanic::call(|| finalize_state(&mut lock_state()), PMI_FAIL)
}

/// Writes the PMI-2 job identifier into `jobid[..jobid_size]`.
///
/// # Safety
/// If `jobid` is non-null and `jobid_size > 0`, it must be writable for `jobid_size` bytes.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Job_GetId(jobid: *mut c_char, jobid_size: c_int) -> c_int {
    AbortOnPanic::call(
        || {
            if jobid.is_null() || jobid_size <= 0 {
                return PMI_ERR_INVALID_ARG;
            }
            let id = match job_get_id_state(&mut lock_state()) {
                Ok(id) => id,
                Err(code) => return code,
            };
            // SAFETY: `write_c_str` validates non-null, positive length, and capacity.
            unsafe { write_c_str(jobid, jobid_size, &id) }
        },
        PMI_FAIL,
    )
}

/// Returns this process's PMI-2 rank.
///
/// # Safety
/// `rank` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Job_GetRank(rank: *mut c_int) -> c_int {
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

/// Returns the total number of ranks in the PMI-2 job.
///
/// # Safety
/// `size` must be a valid aligned writable pointer to `c_int` (or null).
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Info_GetSize(size: *mut c_int) -> c_int {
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

/// Queries a job-level PMI-2 info attribute.
///
/// # Safety
/// If non-null, `name` must be a valid NUL-terminated C string, `found` must be aligned
/// and writable for one `c_int`, and `value` must be writable for `valuelen` bytes.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Info_GetJobAttr(
    name: *const c_char,
    value: *mut c_char,
    valuelen: c_int,
    found: *mut c_int,
) -> c_int {
    AbortOnPanic::call(
        || {
            if value.is_null() || valuelen <= 0 || found.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            // SAFETY: `read_c_bytes` checks null before converting via `CStr::from_ptr`.
            let Ok(name) = (unsafe { read_c_bytes(name) }) else {
                return PMI_ERR_INVALID_ARG;
            };
            match info_get_job_attr_state(&mut lock_state(), name) {
                Ok(Some(bytes)) => {
                    // SAFETY: `value` and `found` were validated above.
                    unsafe {
                        let rc = write_c_str(value, valuelen, &bytes);
                        if rc != PMI_SUCCESS {
                            return rc;
                        }
                        write_c_int(found, 1)
                    }
                }
                Ok(None) => {
                    // SAFETY: `found` was verified non-null above.
                    unsafe { write_c_int(found, 0) }
                }
                Err(code) => code,
            }
        },
        PMI_FAIL,
    )
}

/// Stores a node-local PMI-2 info attribute.
///
/// # Safety
/// If non-null, `name` and `value` must be valid NUL-terminated C strings.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Info_PutNodeAttr(
    name: *const c_char,
    value: *const c_char,
) -> c_int {
    AbortOnPanic::call(
        || {
            // SAFETY: `read_c_bytes` checks null before converting via `CStr::from_ptr`.
            let (name, value) = unsafe {
                match (read_c_bytes(name), read_c_bytes(value)) {
                    (Ok(k), Ok(v)) => (k, v),
                    _ => return PMI_ERR_INVALID_ARG,
                }
            };
            info_put_node_attr_state(&mut lock_state(), name, value)
        },
        PMI_FAIL,
    )
}

/// Queries a node-local PMI-2 info attribute, optionally waiting until present.
///
/// # Safety
/// If non-null, `name` must be a valid NUL-terminated C string, `found` must be aligned
/// and writable for one `c_int`, and `value` must be writable for `valuelen` bytes.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Info_GetNodeAttr(
    name: *const c_char,
    value: *mut c_char,
    valuelen: c_int,
    found: *mut c_int,
    waitfor: c_int,
) -> c_int {
    AbortOnPanic::call(
        || {
            if value.is_null() || valuelen <= 0 || found.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            // SAFETY: `read_c_bytes` checks null before converting via `CStr::from_ptr`.
            let Ok(name) = (unsafe { read_c_bytes(name) }) else {
                return PMI_ERR_INVALID_ARG;
            };
            match info_get_node_attr_state(&mut lock_state(), name, waitfor != 0) {
                Ok(Some(bytes)) => {
                    // SAFETY: `value` and `found` were validated above.
                    unsafe {
                        let rc = write_c_str(value, valuelen, &bytes);
                        if rc != PMI_SUCCESS {
                            return rc;
                        }
                        write_c_int(found, 1)
                    }
                }
                Ok(None) => {
                    // SAFETY: `found` was verified non-null above.
                    unsafe { write_c_int(found, 0) }
                }
                Err(code) => code,
            }
        },
        PMI_FAIL,
    )
}

/// Puts a `(name, value)` entry into the PMI-2 KVS.
///
/// # Safety
/// If non-null, `name` and `value` must be valid NUL-terminated C strings.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_KVS_Put(name: *const c_char, value: *const c_char) -> c_int {
    AbortOnPanic::call(
        || {
            // SAFETY: `read_c_bytes` checks null before converting via `CStr::from_ptr`.
            let (name, value) = unsafe {
                match (read_c_bytes(name), read_c_bytes(value)) {
                    (Ok(k), Ok(v)) => (k, v),
                    _ => return PMI_ERR_INVALID_ARG,
                }
            };
            kvs_put_state(&mut lock_state(), name, value)
        },
        PMI_FAIL,
    )
}

/// Executes a PMI-2 KVS fence across all ranks and nodes.
///
/// # Safety
/// Caller must obey the standard PMI-2 lifecycle.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_KVS_Fence() -> c_int {
    AbortOnPanic::call(|| kvs_fence_state(&mut lock_state()), PMI_FAIL)
}

/// Retrieves a value from the PMI-2 KVS.
///
/// # Safety
/// If non-null, `jobid` and `name` must be valid NUL-terminated C strings, `vallen` must
/// be aligned and writable for one `c_int`, and `value` must be writable for `valuelen`
/// bytes.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_KVS_Get(
    jobid: *const c_char,
    src_pmi_id: c_int,
    name: *const c_char,
    value: *mut c_char,
    valuelen: c_int,
    vallen: *mut c_int,
) -> c_int {
    AbortOnPanic::call(
        || {
            if value.is_null() || valuelen <= 0 || vallen.is_null() {
                return PMI_ERR_INVALID_ARG;
            }
            // SAFETY: `read_c_bytes` checks null before converting via `CStr::from_ptr`.
            let Ok(name) = (unsafe { read_c_bytes(name) }) else {
                return PMI_ERR_INVALID_ARG;
            };
            let jobid = if jobid.is_null() {
                None
            } else {
                // SAFETY: Non-null `jobid` is guaranteed NUL-terminated by caller.
                match unsafe { read_c_bytes(jobid) } {
                    Ok(bytes) => Some(bytes),
                    Err(code) => return code,
                }
            };
            match kvs_get_state(&mut lock_state(), jobid, src_pmi_id, name) {
                Ok(Some(bytes)) => {
                    // SAFETY: `value` and `vallen` were validated above.
                    unsafe {
                        let rc = write_c_str(value, valuelen, &bytes);
                        if rc != PMI_SUCCESS {
                            return rc;
                        }
                        let len = c_int::try_from(bytes.len()).unwrap_or(c_int::MAX);
                        write_c_int(vallen, len)
                    }
                }
                Ok(None) => {
                    // SAFETY: `vallen` was verified non-null above.
                    let rc = unsafe { write_c_int(vallen, 0) };
                    if rc != PMI_SUCCESS {
                        return rc;
                    }
                    PMI_ERR_INVALID_KEY
                }
                Err(code) => code,
            }
        },
        PMI_FAIL,
    )
}

/// Aborts the PMI-2 job with optional diagnostic message `msg`.
///
/// # Safety
/// If non-null, `msg` must be a valid NUL-terminated C string.
// SAFETY: Exported C ABI symbol required by the standard PMI-2 library interface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PMI2_Abort(flag: c_int, msg: *const c_char) -> c_int {
    AbortOnPanic::call(
        || {
            let msg = if msg.is_null() {
                &[][..]
            } else {
                // SAFETY: Caller guarantees non-null `msg` is NUL-terminated.
                match unsafe { read_c_bytes(msg) } {
                    Ok(bytes) => bytes,
                    Err(code) => return code,
                }
            };
            let _abort_rc = abort_wire(&mut lock_state(), flag, msg);
            std::process::exit(1);
        },
        PMI_FAIL,
    )
}
