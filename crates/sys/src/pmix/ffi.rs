//! The raw side of `libpmix`: its types, the functions that are looked up in it, and the
//! table of functions that it calls in turn.

use std::ffi::{CStr, c_void};
use std::io;

use libc::{c_char, c_int};

use super::{Answer, Event, push};

pub(super) const MAX_NSLEN: usize = 255;
const RANK_WILDCARD: u32 = u32::MAX - 1;

pub(super) type Status = c_int;
pub(super) const SUCCESS: Status = 0;
pub(super) const NOT_FOUND: Status = -46;
const NOT_SUPPORTED: Status = -47;
pub(super) const OPERATION_SUCCEEDED: Status = -157;

/// `pmix_proc_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(super) struct Proc {
    pub(super) nspace: [c_char; MAX_NSLEN + 1],
    pub(super) rank: u32,
}

const _: () = assert!(std::mem::offset_of!(Proc, nspace) == 0);
const _: () = assert!(std::mem::offset_of!(Proc, rank) == MAX_NSLEN + 1);

/// `pmix_op_cbfunc_t`.
pub(super) type OpDone = unsafe extern "C" fn(Status, *mut c_void);
/// `pmix_release_cbfunc_t`.
pub(super) type Release = unsafe extern "C" fn(*mut c_void);
/// `pmix_modex_cbfunc_t`.
pub(super) type ModexDone =
    unsafe extern "C" fn(Status, *const c_char, usize, *mut c_void, Option<Release>, *mut c_void);
/// `pmix_dmodex_response_fn_t`.
pub(super) type DmodexDone = unsafe extern "C" fn(Status, *mut c_char, usize, *mut c_void);

type ClientFn =
    unsafe extern "C" fn(*const Proc, *mut c_void, Option<OpDone>, *mut c_void) -> Status;
type AbortFn = unsafe extern "C" fn(
    *const Proc,
    *mut c_void,
    Status,
    *const c_char,
    *mut Proc,
    usize,
    Option<OpDone>,
    *mut c_void,
) -> Status;
type FenceFn = unsafe extern "C" fn(
    *const Proc,
    usize,
    *const c_void,
    usize,
    *mut c_char,
    usize,
    Option<ModexDone>,
    *mut c_void,
) -> Status;
type ModexFn = unsafe extern "C" fn(
    *const Proc,
    *const c_void,
    usize,
    Option<ModexDone>,
    *mut c_void,
) -> Status;
type JobControlFn = unsafe extern "C" fn(
    *const Proc,
    *const Proc,
    usize,
    *const c_void,
    usize,
    *const c_void,
    *mut c_void,
) -> Status;

/// The start of `pmix_server_module_t`. What is not offered is left empty, and the library
/// reads as many entries as its own version has.
#[repr(C)]
pub(super) struct Module {
    client_connected: ClientFn,
    client_finalized: ClientFn,
    abort: AbortFn,
    fence_nb: FenceFn,
    direct_modex: ModexFn,
    /// Publishing, spawning, connecting, events and the like.
    unused: [usize; 14],
    job_control: JobControlFn,
    rest: [usize; 25],
}

// The same place in every version from 3 to 5.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::offset_of!(Module, job_control) == 19 * 8);

impl Module {
    pub(super) fn new() -> Self {
        Self {
            client_connected: client,
            client_finalized: client,
            abort,
            fence_nb: fence,
            direct_modex: modex,
            unused: [0; 14],
            job_control,
            rest: [0; 25],
        }
    }
}

/// `pmix_server_init`, with the attributes of [`super::info`].
pub(super) type Init = unsafe extern "C" fn(*mut Module, *mut c_void, usize) -> Status;
/// `PMIx_generate_regex` and `PMIx_generate_ppn`.
pub(super) type Regex = unsafe extern "C" fn(*const c_char, *mut *mut c_char) -> Status;
type RegisterNspace =
    unsafe extern "C" fn(*const c_char, c_int, *mut c_void, usize, OpDone, *mut c_void) -> Status;
type RegisterClient = unsafe extern "C" fn(
    *const Proc,
    libc::uid_t,
    libc::gid_t,
    *mut c_void,
    OpDone,
    *mut c_void,
) -> Status;
type SetupFork = unsafe extern "C" fn(*const Proc, *mut *mut *mut c_char) -> Status;
type Dmodex = unsafe extern "C" fn(*const Proc, DmodexDone, *mut c_void) -> Status;
type Describe = unsafe extern "C" fn(Status) -> *const c_char;
type GetVersion = unsafe extern "C" fn() -> *const c_char;
type DeregisterNspace = unsafe extern "C" fn(*const c_char, OpDone, *mut c_void);
type Finalize = unsafe extern "C" fn() -> Status;

/// The functions of the library.
#[derive(Clone, Copy, Debug)]
pub(super) struct Api {
    pub(super) init: Init,
    pub(super) node_regex: Regex,
    pub(super) ppn_regex: Regex,
    pub(super) register_nspace: RegisterNspace,
    pub(super) register_client: RegisterClient,
    pub(super) setup_fork: SetupFork,
    pub(super) dmodex: Dmodex,
    pub(super) deregister_nspace: DeregisterNspace,
    pub(super) finalize: Finalize,
    describe: Describe,
    get_version: GetVersion,
}

/// Looks up a function.
fn symbol(library: *mut c_void, name: &CStr) -> io::Result<*mut c_void> {
    // SAFETY: a handle from `dlopen` and a NUL-terminated name.
    let found = unsafe { libc::dlsym(library, name.as_ptr()) };
    if found.is_null() {
        let text = format!("libpmix lacks {}", name.to_string_lossy());
        return Err(io::Error::new(io::ErrorKind::Unsupported, text));
    }
    Ok(found)
}

macro_rules! function {
    ($library:expr, $name:literal, $type:ty) => {{
        let address = symbol($library, $name)?;
        // SAFETY: the signature is the one of this function in `pmix.h` or `pmix_server.h`.
        unsafe { std::mem::transmute::<*mut c_void, $type>(address) }
    }};
}

/// Why `dlopen` failed.
fn load_error() -> String {
    // SAFETY: returns a message of the C library, or null.
    let text = unsafe { libc::dlerror() };
    if text.is_null() {
        return "libpmix.so.2 cannot be loaded".to_owned();
    }
    // SAFETY: a NUL-terminated string that stays until the next call.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

impl Api {
    pub(super) fn load() -> io::Result<Self> {
        if cfg!(not(target_pointer_width = "64")) {
            let why = "PMIx is served on 64-bit machines only";
            return Err(io::Error::new(io::ErrorKind::Unsupported, why));
        }
        // The components that the library loads in turn need its symbols: `RTLD_GLOBAL`.
        // SAFETY: loading the site's library runs its initialisers, which are safe to run.
        let library =
            unsafe { libc::dlopen(c"libpmix.so.2".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        if library.is_null() {
            let why = format!("PMIx needs libpmix: {}", load_error());
            return Err(io::Error::new(io::ErrorKind::NotFound, why));
        }
        Ok(Self {
            init: function!(library, c"PMIx_server_init", Init),
            node_regex: function!(library, c"PMIx_generate_regex", Regex),
            ppn_regex: function!(library, c"PMIx_generate_ppn", Regex),
            register_nspace: function!(library, c"PMIx_server_register_nspace", RegisterNspace),
            register_client: function!(library, c"PMIx_server_register_client", RegisterClient),
            setup_fork: function!(library, c"PMIx_server_setup_fork", SetupFork),
            dmodex: function!(library, c"PMIx_server_dmodex_request", Dmodex),
            deregister_nspace: function!(
                library,
                c"PMIx_server_deregister_nspace",
                DeregisterNspace
            ),
            finalize: function!(library, c"PMIx_server_finalize", Finalize),
            describe: function!(library, c"PMIx_Error_string", Describe),
            get_version: function!(library, c"PMIx_Get_version", GetVersion),
        })
    }

    /// What a status means, in the library's words.
    pub(super) fn describe(&self, status: Status) -> String {
        // SAFETY: a function of one number.
        let text = unsafe { (self.describe)(status) };
        if text.is_null() {
            return format!("status {status}");
        }
        // SAFETY: a NUL-terminated string that the library keeps.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    }

    /// What the library calls itself, such as `OpenPMIx 5.0.9 (PMIx Standard: 5.1)`.
    pub(super) fn version(&self) -> String {
        // SAFETY: a function without arguments.
        let text = unsafe { (self.get_version)() };
        if text.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated string that the library keeps.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    }

    pub(super) fn major(&self) -> u32 {
        major_of(&self.version())
    }
}

/// The first number of a version text, zero if there is none.
pub(super) fn major_of(version: &str) -> u32 {
    let digits = version.split(|c: char| !c.is_ascii_digit());
    let mut numbers = digits.filter(|d| !d.is_empty());
    numbers.next().and_then(|d| d.parse().ok()).unwrap_or(0)
}

/// The status of what was done at once, for the callbacks that are answered right away.
fn answered(done: Option<OpDone>, data: *mut c_void) -> Status {
    if let Some(done) = done {
        // SAFETY: the callback and its argument came with the request, which is answered once.
        unsafe { done(SUCCESS, data) };
    }
    SUCCESS
}

/// A process connected or finished: nothing to add.
unsafe extern "C" fn client(
    _: *const Proc,
    _: *mut c_void,
    done: Option<OpDone>,
    data: *mut c_void,
) -> Status {
    let mut firewall = crate::AbortOnPanic::armed();
    let status = answered(done, data);
    firewall.disarm();
    status
}

unsafe extern "C" fn abort(
    proc: *const Proc,
    _: *mut c_void,
    status: Status,
    message: *const c_char,
    _: *mut Proc,
    _: usize,
    done: Option<OpDone>,
    data: *mut c_void,
) -> Status {
    let mut firewall = crate::AbortOnPanic::armed();
    // SAFETY: the library gives a valid process, or null.
    let rank = unsafe { proc.as_ref() }.map_or(0, |p| p.rank);
    let message = if message.is_null() {
        String::new()
    } else {
        // SAFETY: a NUL-terminated string of the library.
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    };
    push(Event::Abort {
        rank,
        status,
        message,
    });
    let rc = answered(done, data);
    firewall.disarm();
    rc
}

unsafe extern "C" fn fence(
    procs: *const Proc,
    nprocs: usize,
    _: *const c_void,
    _: usize,
    data: *mut c_char,
    ndata: usize,
    done: Option<ModexDone>,
    cbdata: *mut c_void,
) -> Status {
    let mut firewall = crate::AbortOnPanic::armed();
    let procs = if procs.is_null() || nprocs == 0 || !procs.is_aligned() {
        &[][..]
    } else {
        // SAFETY: checked non-null, non-empty, and aligned; the library gives `nprocs` processes.
        unsafe { std::slice::from_raw_parts(procs, nprocs) }
    };
    let mut ranks: Vec<u32> = procs.iter().map(|p| p.rank).collect();
    if ranks.contains(&RANK_WILDCARD) {
        ranks.clear();
    }
    ranks.sort_unstable();
    ranks.dedup();
    let given = if data.is_null() || ndata == 0 {
        Vec::new()
    } else {
        // SAFETY: checked non-null and non-empty; `ndata` bytes of the library's.
        unsafe { std::slice::from_raw_parts(data.cast::<u8>(), ndata) }.to_vec()
    };
    // SAFETY: the library hands the data over to its host, which frees it.
    unsafe { libc::free(data.cast()) };
    let Some(call) = done else {
        firewall.disarm();
        return NOT_FOUND;
    };
    push(Event::Fence {
        ranks,
        data: given,
        done: Answer { call, data: cbdata },
    });
    firewall.disarm();
    SUCCESS
}

/// The library removes by itself what a process asks to have removed once it is gone, such
/// as files of shared memory, but only for a host that has this entry. Nothing else that may
/// be asked here is offered.
unsafe extern "C" fn job_control(
    _: *const Proc,
    _: *const Proc,
    _: usize,
    _: *const c_void,
    _: usize,
    _: *const c_void,
    _: *mut c_void,
) -> Status {
    NOT_SUPPORTED
}

unsafe extern "C" fn modex(
    proc: *const Proc,
    _: *const c_void,
    _: usize,
    done: Option<ModexDone>,
    cbdata: *mut c_void,
) -> Status {
    let mut firewall = crate::AbortOnPanic::armed();
    // SAFETY: the library gives a valid process, or null.
    let proc = unsafe { proc.as_ref() };
    let (Some(proc), Some(call)) = (proc, done) else {
        firewall.disarm();
        return NOT_FOUND;
    };
    push(Event::Want {
        rank: proc.rank,
        done: Answer { call, data: cbdata },
    });
    firewall.disarm();
    SUCCESS
}

/// The answer of [`super::Server::ask`]; `data` is its tag.
pub(super) unsafe extern "C" fn modex_done(
    status: Status,
    bytes: *mut c_char,
    size: usize,
    data: *mut c_void,
) {
    let mut firewall = crate::AbortOnPanic::armed();
    let found = if status == SUCCESS && !bytes.is_null() {
        if size == 0 {
            Some(Vec::new())
        } else {
            // SAFETY: checked non-null and non-empty; `size` bytes valid during callback.
            Some(unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), size) }.to_vec())
        }
    } else {
        (status == SUCCESS).then(Vec::new)
    };
    push(Event::Have {
        tag: data as usize as u64,
        data: found,
    });
    firewall.disarm();
}
