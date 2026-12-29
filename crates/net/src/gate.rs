//! A door to the controller for programs that are given no more than one scope holds.
//!
//! [`serve`] listens on a socket of its own and passes each connection on to the controller,
//! already entered into the scope. An agent in a container that is given only the directory of
//! that socket can submit, watch and cancel within the scope and those below it, and nothing
//! else: it cannot leave the scope, and sees no other jobs. Only plain clients are let through,
//! no node daemon, and no `srun`, which would have to reach the nodes.
//!
//! What it does not protect from: whoever can reach the controller's own socket has no need to
//! come this way, and jobs run as the user, with all of their rights. It keeps what is in a
//! container to a scope as far as the container keeps it from everything else.

use std::io::{self, Read};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::msg::{PROTOCOL, Reply};
use purr_core::step::{FromStep, Knock};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::conn::NO_SIGNAL;
use crate::poll::{Poller, Waker};
use crate::seats::more_descriptors;
use crate::{ClientMsg, Endpoint, Hello, Listener, Role, ServerMsg, encode};

/// Connections passed on at once; each takes two threads and two descriptors.
const MOST: usize = 512;

/// How long a client may take to say what it wants.
const HELLO: Duration = Duration::from_secs(10);

/// How long a controller that is being restarted is waited for, as commands do.
const RESTART: Duration = Duration::from_secs(5);

/// The longest first message of a client, and the longest one of `srun` for a node: it holds
/// the environment of a step.
const GREETING: usize = 4 << 10;
const KNOCK: usize = 16 << 20;

/// The longest answer to `Enter`: an error with its explanation.
const ANSWER: usize = 64 << 10;

/// What `srun` hears.
const NO_SRUN: &str = "srun cannot run here: this socket leads only to the controller";

const LISTENER: u64 = 0;
const STOP: u64 = 1;

/// Where each connection is passed on to, and how.
struct Way {
    controller: PathBuf,
    scope: String,
    job: Option<JobId>,
}

/// Passes the connections of `listener` on to the controller at `controller`, entered into
/// `scope`, until `stop` is woken. `job` is the job that the gate runs in, if it does. Then
/// its connections are closed.
///
/// # Errors
/// If the listener cannot be watched.
pub fn serve(
    listener: Listener,
    controller: PathBuf,
    scope: String,
    job: Option<JobId>,
    stop: Waker,
) -> io::Result<()> {
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort RLIMIT_NOFILE raise
    let _ = more_descriptors();
    let way = Arc::new(Way {
        controller,
        scope,
        job,
    });
    let own = rustix::process::geteuid().as_raw();
    let poller = Poller::new()?;
    poller.add(&listener, LISTENER, false)?;
    poller.add(&stop, STOP, false)?;
    let mut open: Vec<Weak<UnixStream>> = Vec::new();
    let mut ready = Vec::new();
    loop {
        poller.wait(None, &mut ready)?;
        if ready.iter().any(|r| r.token == STOP) {
            break;
        }
        loop {
            let client = match listener.accept() {
                Ok(Some(client)) => client,
                Ok(None) => break,
                // Out of descriptors, most likely: wait for connections to end.
                Err(_) => {
                    thread::sleep(Duration::from_millis(100));
                    break;
                }
            };
            open.retain(|one| one.strong_count() > 0);
            let uid = client.cred().uid;
            if (uid != own && uid != 0) || open.len() >= MOST {
                continue;
            }
            let Ok(client) = blocking(client) else {
                continue;
            };
            let client = Arc::new(client);
            open.push(Arc::downgrade(&client));
            let way = Arc::clone(&way);
            // A client that cannot be given a thread is closed, which it is told by that.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=spawn failure drops client Arc, closing socket to notify peer
            let _ = small_thread().spawn(move || pass(&client, &way));
        }
    }
    for client in open.iter().filter_map(Weak::upgrade) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort shutdown cleanup after stop signal
        let _ = client.shutdown(Shutdown::Both);
    }
    Ok(())
}

fn small_thread() -> thread::Builder {
    thread::Builder::new()
        .name("gate".into())
        .stack_size(256 << 10)
}

fn blocking(end: Endpoint) -> io::Result<UnixStream> {
    let (stream, ..) = end.into_parts();
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Takes what a client says it is, and serves it. Whatever goes wrong closes it.
fn pass(client: &Arc<UnixStream>, way: &Way) {
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort handshake read timeout; peer close follows on failure
    let _ = client.set_read_timeout(Some(HELLO));
    let Ok(body) = frame(client, GREETING) else {
        return;
    };
    // Every version begins with its protocol, and may have roles this one does not know.
    let Ok((protocol, _)) = postcard::take_from_bytes::<u32>(&body) else {
        return;
    };
    if protocol != PROTOCOL {
        let answer = ServerMsg::WrongVersion {
            protocol: PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort WrongVersion reply before closing connection
        let _ = say(client, &answer);
        return;
    }
    match decoded::<Hello>(&body).map(|hello| hello.role) {
        Some(Role::Client) => {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort clear of handshake timeout before relay
            let _ = client.set_read_timeout(None);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=relay errors close client connection on return
            let _ = relay(client, way);
        }
        // `srun`, which names a node and then knocks: it is told why in words.
        Some(Role::Step) if names_and_knocks(client) => {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort refusal message to srun before closing connection
            let _ = say(client, &FromStep::Refused(NO_SRUN.into()));
        }
        _ => {}
    }
}

/// Takes the name of a node and the first message for its daemon, which are what `srun`
/// sends before it listens.
fn names_and_knocks(client: &UnixStream) -> bool {
    let knocked = |body: Vec<u8>| decoded::<Knock>(&body).is_some();
    frame(client, GREETING).is_ok() && frame(client, KNOCK).is_ok_and(knocked)
}

/// Connects a client to the controller, entered into the scope, and copies both ways.
fn relay(client: &Arc<UnixStream>, way: &Way) -> io::Result<()> {
    let server = reach(&way.controller)?;
    let mut hello = Vec::new();
    encode(
        &Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        },
        &mut hello,
    );
    let enter = ClientMsg::Enter {
        scope: way.scope.clone(),
        job: way.job,
    };
    encode(&enter, &mut hello);
    send(&server, &hello)?;
    // The answer to the entry is the gate's to hear. If the entry is refused, the controller
    // refuses all that follows in the same words.
    let answer = frame(&server, ANSWER)?;
    let entered = matches!(
        decoded::<ServerMsg>(&answer),
        Some(ServerMsg::Done(Ok(())) | ServerMsg::Reply(Reply::Refused(_)))
    );
    if !entered {
        let mut as_it_came = (answer.len() as u32).to_le_bytes().to_vec();
        as_it_came.extend_from_slice(&answer);
        send(client, &as_it_came)?;
    }
    let (from, to) = (Arc::clone(client), server.try_clone()?);
    let up = small_thread().spawn(move || {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=relay EOF or error ends upload half and triggers shutdown below
        let _ = copy(&from, &to);
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort write-half shutdown after upload relay ends
        let _ = to.shutdown(Shutdown::Write);
    })?;
    let down = copy(&server, client);
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort client shutdown during relay teardown
    let _ = client.shutdown(Shutdown::Both);
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort server shutdown during relay teardown
    let _ = server.shutdown(Shutdown::Both);
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort join of upload thread during relay teardown
    let _ = up.join();
    down
}

fn reach(controller: &Path) -> io::Result<UnixStream> {
    use io::ErrorKind::{ConnectionRefused, NotFound};
    let until = Instant::now() + RESTART;
    loop {
        match UnixStream::connect(controller) {
            Err(e)
                if matches!(e.kind(), NotFound | ConnectionRefused) && Instant::now() < until =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            connected => return connected,
        }
    }
}

/// The body of the next frame, of at most `most` bytes. Reads nothing beyond it.
fn frame(mut stream: &UnixStream, most: usize) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > most {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    Ok(body)
}

/// The message that a frame's body is, if it is one of this version.
fn decoded<T: DeserializeOwned>(body: &[u8]) -> Option<T> {
    let (message, rest) = postcard::take_from_bytes(body).ok()?;
    rest.is_empty().then_some(message)
}

fn say<T: Serialize>(stream: &UnixStream, message: &T) -> io::Result<()> {
    let mut frame = Vec::new();
    encode(message, &mut frame);
    send(stream, &frame)
}

/// Writes it all. A reader that has gone is an error, never a signal.
fn send(stream: &UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match rustix::net::send(stream, bytes, NO_SIGNAL) {
            Ok(n) => bytes = &bytes[n..],
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Passes on what comes until the sender closes. Descriptors that come with it are dropped.
fn copy(mut from: &UnixStream, to: &UnixStream) -> io::Result<()> {
    let mut buffer = vec![0; 64 << 10];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => send(to, &buffer[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}
