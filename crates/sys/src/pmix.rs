//! The server side of `PMIx`, from the system's `libpmix`, loaded at run time so that nothing
//! has to be installed where no program wants it. Signatures and layouts are those of the
//! public headers of `OpenPMIx` 3 to 5, which agree on all that is used here; only 64-bit
//! machines are served.
//!
//! The library calls back from a thread of its own. What it is given there is copied and
//! queued for [`Server::poll`], and nothing else happens on that thread.

mod ffi;
mod info;
#[cfg(test)]
mod tests;

use std::ffi::{CStr, CString};
use std::io;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use libc::{c_char, c_void};

use self::ffi::{Api, Module, Proc, Status};
use self::info::Infos;

/// How long the library may take over one registration.
const PATIENCE: Duration = Duration::from_secs(30);

/// Where the library's callbacks put what they were told.
struct Sink {
    events: Sender<Event>,
    wake: Box<dyn Fn() + Send + Sync>,
}

/// The library has one server in a process.
static SINK: OnceLock<Sink> = OnceLock::new();

fn push(event: Event) {
    if let Some(sink) = SINK.get() {
        // The loop that reads ends only with the process.
        let _ = sink.events.send(event);
        (sink.wake)();
    }
}

/// What the library asks of us, or tells.
#[derive(Debug)]
pub enum Event {
    /// The ranks of this node in a fence have all reached it.
    Fence {
        /// The ranks of the fence, or none for all of the step.
        ranks: Vec<u32>,
        /// What this node has for the others.
        data: Vec<u8>,
        /// To be answered with what all of them have.
        done: Answer,
    },
    /// A rank wants what a rank of another node has published.
    Want {
        /// The other rank.
        rank: u32,
        /// To be answered with it.
        done: Answer,
    },
    /// What a rank of this node has published, as [`Server::ask`] wanted.
    Have {
        /// As given to `ask`.
        tag: u64,
        /// Its data, unless there is none to be had.
        data: Option<Vec<u8>>,
    },
    /// A rank called abort.
    Abort {
        /// Which.
        rank: u32,
        /// The status it wants to leave with.
        status: i32,
        /// What it said.
        message: String,
    },
}

/// The way back for a [`Event::Fence`] or [`Event::Want`].
#[derive(Debug)]
pub struct Answer {
    call: ffi::ModexDone,
    data: *mut c_void,
}

// SAFETY: the library takes the answer from any thread; `data` is its own and only passed back.
unsafe impl Send for Answer {}

impl Answer {
    /// Gives the library what was asked for, or says that there is none.
    pub fn answer(self, data: Option<Vec<u8>>) {
        let Some(data) = data else {
            // SAFETY: the callback and its argument came with the request, which is answered
            // once.
            unsafe {
                (self.call)(
                    ffi::NOT_FOUND,
                    std::ptr::null(),
                    0,
                    self.data,
                    None,
                    std::ptr::null_mut(),
                );
            };
            return;
        };
        let (bytes, len) = (data.as_ptr().cast(), data.len());
        let kept = Box::into_raw(Box::new(data));
        // SAFETY: as above; the data lives until the library calls `release` on it.
        unsafe {
            (self.call)(
                ffi::SUCCESS,
                bytes,
                len,
                self.data,
                Some(release),
                kept.cast(),
            );
        };
    }
}

/// Frees what [`Answer::answer`] lent to the library.
unsafe extern "C" fn release(data: *mut c_void) {
    let mut firewall = crate::AbortOnPanic::armed();
    // SAFETY: a box of `answer` that the library is done with.
    let data = unsafe { Box::from_raw(data.cast::<Vec<u8>>()) };
    drop(data);
    firewall.disarm();
}

/// A step as the library is told of it.
#[derive(Debug)]
pub struct Step<'a> {
    /// The name of its processes.
    pub namespace: &'a str,
    /// Its job and step, as they are called elsewhere.
    pub id: &'a str,
    /// Where the files of the session go; it exists.
    pub dir: &'a str,
    /// The names of the nodes and the ranks on each, in the order of the step.
    pub nodes: &'a [(String, Vec<u32>)],
    /// Which of the nodes this is.
    pub node: usize,
    /// Whom the processes run as.
    pub uid: u32,
    /// And their group.
    pub gid: u32,
}

/// The one server of this process.
#[derive(Debug)]
pub struct Server {
    api: Api,
    events: Receiver<Event>,
    namespace: Proc,
}

/// Loads the library and says which it is, without starting it: its major version and what
/// it calls itself.
///
/// # Errors
/// If there is no `libpmix` that can be used, and why.
pub fn version() -> io::Result<(u32, String)> {
    let api = Api::load()?;
    Ok((api.major(), api.version()))
}

fn check(api: &Api, status: Status, doing: &str) -> io::Result<()> {
    if status == ffi::SUCCESS || status == ffi::OPERATION_SUCCEEDED {
        return Ok(());
    }
    let why = api.describe(status);
    Err(io::Error::other(format!("PMIx cannot {doing}: {why}")))
}

/// Calls a function of the library that says through a callback when it is done.
fn completed(
    api: &Api,
    doing: &str,
    call: impl FnOnce(ffi::OpDone, *mut c_void) -> Status,
) -> io::Result<()> {
    let (send, receive) = mpsc::channel::<Status>();
    let data = Box::into_raw(Box::new(send));
    let status = call(done, data.cast());
    if status != ffi::SUCCESS {
        // The callback is not called for what failed or was done at once.
        // SAFETY: the box was made above and nobody else has it.
        drop(unsafe { Box::from_raw(data) });
        return check(api, status, doing);
    }
    match receive.recv_timeout(PATIENCE) {
        Ok(status) => check(api, status, doing),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("PMIx did not {doing}"),
        )),
    }
}

unsafe extern "C" fn done(status: Status, data: *mut c_void) {
    let mut firewall = crate::AbortOnPanic::armed();
    // SAFETY: the box that `completed` handed over, called once.
    let send = unsafe { Box::from_raw(data.cast::<Sender<Status>>()) };
    // The other end may have given up.
    let _ = send.send(status);
    firewall.disarm();
}

fn name_of(proc: &str) -> io::Result<Proc> {
    let mut nspace = [0; ffi::MAX_NSLEN + 1];
    if proc.len() > ffi::MAX_NSLEN || proc.bytes().any(|b| b == 0) {
        return Err(io::Error::other("not a PMIx namespace"));
    }
    for (slot, byte) in nspace.iter_mut().zip(proc.bytes()) {
        *slot = byte as c_char;
    }
    Ok(Proc { nspace, rank: 0 })
}

/// A list of numbers as `PMIx` writes one, such as `0,1,2`.
fn listed(ranks: &[u32]) -> String {
    let words: Vec<String> = ranks.iter().map(ToString::to_string).collect();
    words.join(",")
}

impl Server {
    /// Starts the server, which keeps its files in `dir`. `wake` is called whenever something
    /// is queued for [`Self::poll`].
    ///
    /// # Errors
    /// If the library cannot be loaded or started.
    pub fn start(dir: &str, wake: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let api = Api::load()?;
        let (send, events) = mpsc::channel();
        let sink = Sink {
            events: send,
            wake: Box::new(wake),
        };
        SINK.set(sink)
            .map_err(|_| io::Error::other("PMIx is started already"))?;
        // The library keeps the table for as long as the process lives.
        let module = Box::leak(Box::new(Module::new()));
        let mut info = Infos::default();
        info.string(info::SERVER_TMPDIR, dir)?;
        info.string(info::SYSTEM_TMPDIR, dir)?;
        let (list, len) = info.raw();
        // SAFETY: a table and attributes that are valid for the call, the table for ever.
        let status = unsafe { (api.init)(module, list, len) };
        check(&api, status, "start")?;
        Ok(Self {
            api,
            events,
            namespace: name_of("")?,
        })
    }

    fn regex(&self, list: &str, function: ffi::Regex) -> io::Result<String> {
        let input = CString::new(list)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string and a place for the result, which we then own.
        let status = unsafe { function(input.as_ptr(), &raw mut out) };
        check(&self.api, status, "describe the nodes")?;
        if out.is_null() {
            return Err(io::Error::other("PMIx cannot describe the nodes"));
        }
        // SAFETY: a NUL-terminated string of the library, which says so.
        let text = unsafe { CStr::from_ptr(out) };
        let text = text.to_string_lossy().into_owned();
        // SAFETY: allocated by the library with the C allocator and handed to us.
        unsafe { libc::free(out.cast()) };
        // A compressed form is not text; `PMIX_MCA_preg=native` keeps it from being made.
        if text.starts_with("blob") {
            return Err(io::Error::other(
                "libpmix compresses node lists; set PMIX_MCA_preg=native",
            ));
        }
        Ok(text)
    }

    /// Tells the library about a step and its processes on this node.
    ///
    /// # Errors
    /// If the library refuses.
    pub fn register(&mut self, step: &Step<'_>) -> io::Result<()> {
        self.namespace = name_of(step.namespace)?;
        let names: Vec<&str> = step.nodes.iter().map(|n| n.0.as_str()).collect();
        let ranks: Vec<String> = step.nodes.iter().map(|n| listed(&n.1)).collect();
        let map = self.regex(&names.join(","), self.api.node_regex)?;
        let procs = self.regex(&ranks.join(";"), self.api.ppn_regex)?;
        let here = step.nodes.get(step.node);
        let (name, local) = here.map_or(("", &[][..]), |n| (n.0.as_str(), n.1.as_slice()));
        let total: usize = step.nodes.iter().map(|n| n.1.len()).sum();
        let (total, local_size) = (total as u32, local.len() as u32);
        let mut job = Infos::default();
        job.string(info::JOBID, step.id)?;
        for key in [
            info::UNIV_SIZE,
            info::JOB_SIZE,
            info::MAX_PROCS,
            info::APP_SIZE,
        ] {
            job.u32(key, total)?;
        }
        job.u32(info::APPNUM, 0)?;
        job.rank(info::APPLDR, 0)?;
        job.rank(info::NPROC_OFFSET, 0)?;
        job.u32(info::NUM_NODES, step.nodes.len() as u32)?;
        job.string(info::NODE_MAP, &map)?;
        job.string(info::PROC_MAP, &procs)?;
        job.u32(info::NODEID, step.node as u32)?;
        job.string(info::HOSTNAME, name)?;
        job.u32(info::NODE_SIZE, local_size)?;
        job.u32(info::LOCAL_SIZE, local_size)?;
        job.string(info::LOCAL_PEERS, &listed(local))?;
        job.rank(info::LOCALLDR, local.first().copied().unwrap_or(0))?;
        let session = format!("{}/{}", step.dir, step.namespace);
        std::fs::create_dir_all(&session)?;
        job.string(info::TMPDIR, step.dir)?;
        job.string(info::NSDIR, &session)?;
        job.flag(info::RMCLEAN, true)?;
        for (node, (name, ranks)) in step.nodes.iter().enumerate() {
            for (local, &rank) in ranks.iter().enumerate() {
                let mut proc = Infos::default();
                proc.rank(info::RANK, rank)?;
                proc.u32(info::APPNUM, 0)?;
                proc.rank(info::APP_RANK, rank)?;
                proc.rank(info::GLOBAL_RANK, rank)?;
                proc.u16(info::LOCAL_RANK, local as u16)?;
                proc.u16(info::NODE_RANK, local as u16)?;
                proc.u32(info::NODEID, node as u32)?;
                proc.string(info::HOSTNAME, name)?;
                job.array(info::PROC_DATA, proc)?;
            }
        }
        let (list, len) = job.raw();
        let count = local.len() as libc::c_int;
        let register = self.api.register_nspace;
        let namespace = self.namespace.nspace;
        completed(&self.api, "take the step", |call, data| {
            // SAFETY: the name and the attributes live until the callback, which is waited for.
            unsafe { register(namespace.as_ptr(), count, list, len, call, data) }
        })?;
        for &rank in local {
            let proc = Proc {
                nspace: self.namespace.nspace,
                rank,
            };
            let register = self.api.register_client;
            completed(&self.api, "take a process", |call, data| {
                // SAFETY: the process lives until the callback, which is waited for.
                unsafe {
                    register(
                        &raw const proc,
                        step.uid,
                        step.gid,
                        std::ptr::null_mut(),
                        call,
                        data,
                    )
                }
            })?;
        }
        Ok(())
    }

    /// The variables that a process of this node needs to find the server.
    ///
    /// # Errors
    /// If the library has nothing to say about it.
    pub fn environment(&self, rank: u32) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let proc = Proc {
            nspace: self.namespace.nspace,
            rank,
        };
        let mut env: *mut *mut c_char = std::ptr::null_mut();
        let setup = self.api.setup_fork;
        // SAFETY: a registered process and a place for a list that the library allocates.
        let status = unsafe { setup(&raw const proc, &raw mut env) };
        check(&self.api, status, "set up a process")?;
        let mut out = Vec::new();
        let mut at = env;
        while !at.is_null() {
            // SAFETY: the list ends with a null pointer, and we stop there.
            let entry = unsafe { *at };
            if entry.is_null() {
                break;
            }
            // SAFETY: a NUL-terminated string of the list.
            let bytes = unsafe { CStr::from_ptr(entry) }.to_bytes();
            if let Some(split) = bytes.iter().position(|&b| b == b'=') {
                out.push((bytes[..split].to_vec(), bytes[split + 1..].to_vec()));
            }
            // SAFETY: allocated by the library with the C allocator and handed to us.
            unsafe { libc::free(entry.cast()) };
            // SAFETY: the next entry is within the list, as this one was not the last.
            at = unsafe { at.add(1) };
        }
        // SAFETY: the list itself, allocated with the C allocator.
        unsafe { libc::free(env.cast()) };
        Ok(out)
    }

    /// Ends the server: what its processes asked to have removed once they are gone, such as
    /// files of shared memory, is removed.
    pub fn finish(self) {
        let namespace = self.namespace.nspace;
        let deregister = self.api.deregister_nspace;
        // Should it fail, what is left goes with the directory of the step.
        let _ = completed(&self.api, "forget the step", |call, data| {
            // SAFETY: the name lives until the callback, which is waited for.
            unsafe { deregister(namespace.as_ptr(), call, data) };
            ffi::SUCCESS
        });
        let finalize = self.api.finalize;
        // SAFETY: the server was started, and `self` is not used again.
        unsafe { finalize() };
    }

    /// The next thing the library has asked or told.
    pub fn poll(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Asks what rank `rank` of this node has published, to be heard as [`Event::Have`] with
    /// `tag`. False if the library refuses to look.
    pub fn ask(&self, rank: u32, tag: u64) -> bool {
        let proc = Proc {
            nspace: self.namespace.nspace,
            rank,
        };
        let request = self.api.dmodex;
        // SAFETY: the library copies the process; the tag travels as the pointer it gives back.
        let status = unsafe {
            request(
                &raw const proc,
                ffi::modex_done,
                tag as usize as *mut c_void,
            )
        };
        status == ffi::SUCCESS
    }
}
