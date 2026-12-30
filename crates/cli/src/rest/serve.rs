//! The listening side. Each connection is served by a thread of its own, and none may hold up
//! the others: whatever is read or written has a deadline, and the connections of one source,
//! and of all together, are counted, as are the bytes of the bodies they send.

mod listen;
mod stream;

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use purr_core::spec::Cred;
use purr_net::http::{self, Framing, Head, Response};
use purr_net::poll::Poller;
use purr_net::seats::more_descriptors;
use purr_net::sparing::Sparing;
use purr_net::tls13::Tls13ServerConfig;
use rustix::process::Signal;

use super::auth::{self, Peer, Proof, Way, Who};
use super::options::{Auth, Listen, Options};
use super::reply::Failure;
use super::route::{self, Call, Found, Route};
use super::yaml::{self, Format};
use super::{events, openapi};
use crate::ctl::CtlError;
use crate::json::{Closing, Json, Remark};
use crate::launch::Signals;
use listen::{Listener, bind, standard_input};
use stream::{Stream, Timed};

/// The stack of the thread of a connection: what is decoded is not deep.
const STACK: usize = 512 << 10;
/// How long a connection may stay open without a request.
const IDLE: Duration = Duration::from_secs(60);
/// How long a request may take to arrive, however slowly.
const REQUEST: Duration = Duration::from_secs(30);
/// How long whoever asked may take to accept the answer.
const ANSWER: Duration = Duration::from_secs(60);
/// The longest head of a request.
const HEAD: usize = 16 << 10;
/// The longest body of a request: a script and an environment of 4 MiB each, written as JSON.
const BODY: usize = 16 << 20;
/// What the bodies of all requests that are being worked on may take up together.
const BODIES: usize = 128 << 20;

/// Whose connection it is, for counting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Source {
    User(u32),
    Host(IpAddr),
}

fn source(peer: &Peer) -> Source {
    match peer {
        Peer::Local(cred) => Source::User(cred.uid),
        Peer::Net(address) => Source::Host(match address.ip().to_canonical() {
            // One machine has a whole network of these addresses.
            IpAddr::V6(v6) => {
                let [a, b, c, d, ..] = v6.segments();
                IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
            }
            v4 @ IpAddr::V4(_) => v4,
        }),
    }
}

/// What one source holds of the server.
#[derive(Debug, Default)]
struct Held {
    connections: usize,
    /// Bytes of bodies in memory.
    bytes: usize,
}

/// What all connections share.
#[derive(Debug)]
struct Server {
    auth: Auth,
    most: usize,
    held: Mutex<HashMap<Source, Held>>,
    /// What the controller last answered `/readyz`, and when.
    ready: Mutex<Option<(Instant, bool)>>,
    /// Tokens that were refused are noted only so often.
    refused: Mutex<Sparing>,
}

/// Room for a body, given back when it is dropped.
struct Room<'s> {
    server: &'s Server,
    source: Source,
    size: usize,
}

impl Drop for Room<'_> {
    fn drop(&mut self) {
        if let Some(held) = self.server.held().get_mut(&self.source) {
            held.bytes -= self.size;
        }
    }
}

/// Whether the connection stays for another request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Keep,
    Close,
}

impl Server {
    fn new(options: &Options) -> Self {
        Self {
            auth: options.auth,
            most: options.most,
            held: Mutex::default(),
            ready: Mutex::default(),
            refused: Mutex::default(),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<Source, Held>> {
        // The counts are right whatever happened to who held the lock.
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts a connection, unless there are too many: of one source no more than half of all
    /// there may be, so that others get through.
    fn enter(&self, source: Source) -> bool {
        let mut held = self.held();
        let all: usize = held.values().map(|h| h.connections).sum();
        let theirs = held.get(&source).map_or(0, |h| h.connections);
        let room = all < self.most && theirs < (self.most / 2).max(1);
        if room {
            held.entry(source).or_default().connections += 1;
        }
        room
    }

    fn leave(&self, source: Source) {
        let mut held = self.held();
        if let Some(theirs) = held.get_mut(&source) {
            theirs.connections -= 1;
            if theirs.connections == 0 {
                held.remove(&source);
            }
        }
    }

    /// Takes room for a body, of which too one source gets no more than half of all.
    fn room(&self, source: Source, size: usize) -> Option<Room<'_>> {
        let mut held = self.held();
        let all: usize = held.values().map(|h| h.bytes).sum();
        let theirs = held.entry(source).or_default();
        if all + size > BODIES || theirs.bytes + size > BODIES / 2 {
            return None;
        }
        theirs.bytes += size;
        Some(Room {
            server: self,
            source,
            size,
        })
    }

    /// Notes a token that was refused with where it came from, which the controller cannot see.
    fn note_refused(&self, peer: &Peer, why: &CtlError) {
        let from = match peer {
            Peer::Net(address) => address.to_string(),
            Peer::Local(cred) => format!("user {}", cred.uid),
        };
        let line = format!("refused a token from {from}: {why}");
        let mut noted = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        noted.say(line, |line| crate::complain!("slurmrestd", "{line}"));
    }

    /// `/readyz`: asked of the controller at most once a second, however often of the server.
    fn ready(&self) -> Response {
        let mut last = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        let up = match *last {
            Some((at, up)) if at.elapsed() < Duration::from_secs(1) => up,
            _ => {
                // exhaustive-ok: Option<(Instant, bool)> cache miss or stale entry
                let up = answers();
                *last = Some((Instant::now(), up));
                up
            }
        };
        if up {
            plain(200, "READY")
        } else {
            plain(500, "")
        }
    }

    /// Serves a connection in a thread of its own, if there is room for one.
    fn take_in(self: &Arc<Self>, mut stream: Stream, peer: Peer) {
        let from = source(&peer);
        if !self.enter(from) {
            if !stream.is_pending_tls() {
                let why = Failure::new(503, "Too many connections", "try again later", "http");
                let response = document_of(&why, Format::Json);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort 503 response before dropping refused connection
                let _ = response.write(
                    &mut Timed::new(&mut stream, Duration::from_secs(1)),
                    false,
                    false,
                );
            }
            return;
        }
        let server = Arc::clone(self);
        let serve = move || {
            match stream.finish_tls(REQUEST) {
                Ok(mut stream) => {
                    server.converse(&mut stream, &peer);
                    stream.shutdown_tls();
                }
                Err(err) => {
                    if err.kind() != io::ErrorKind::UnexpectedEof {
                        crate::complain!("slurmrestd", "TLS handshake failed: {err}");
                    }
                }
            }
            server.leave(from);
        };
        let thread = std::thread::Builder::new().stack_size(STACK);
        if let Err(e) = thread.spawn(serve) {
            crate::complain!("slurmrestd", "cannot serve a connection: {e}");
            self.leave(from);
        }
    }

    /// One request after the other, as long as the connection is good for more.
    fn converse(&self, stream: &mut Stream, peer: &Peer) {
        let mut reader = BufReader::with_capacity(8 << 10, Timed::new(stream, IDLE));
        loop {
            reader.get_mut().within(IDLE);
            if !reader.fill_buf().is_ok_and(|bytes| !bytes.is_empty()) {
                return;
            }
            reader.get_mut().within(REQUEST);
            if self.exchange(&mut reader, peer) == Next::Close {
                return;
            }
        }
    }

    /// Reads one request and answers it.
    fn exchange(&self, reader: &mut BufReader<Timed<'_>>, peer: &Peer) -> Next {
        let read = http::read_head(reader, HEAD);
        let head = match read.and_then(|head| head.framing().map(|f| (head, f))) {
            Ok(head) => head,
            Err(why) => {
                if let Some(why) = unread(&why) {
                    let out = reader.get_mut();
                    out.within(ANSWER);
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort error response before closing malformed request
                    let _ = document_of(&why, Format::Json).write(out, false, false);
                }
                return Next::Close;
            }
        };
        let (head, framing) = head;
        let request = Request {
            head_only: head.method == "HEAD",
            has_body: framing != Framing::Length(0),
            framing,
            head,
            peer,
        };
        self.respond(reader, &request)
    }
}

/// One request and where it came from.
struct Request<'a> {
    head: Head,
    framing: Framing,
    head_only: bool,
    has_body: bool,
    peer: &'a Peer,
}

impl Request<'_> {
    /// Sends an answer. A body that was not read leaves the connection good for nothing.
    fn send(&self, out: &mut Timed<'_>, response: &Response, body_read: bool) -> Next {
        let keep = self.head.keep_alive() && (body_read || !self.has_body);
        out.within(ANSWER);
        match response.write(out, keep, self.head_only) {
            Ok(()) if keep => Next::Keep,
            _ => Next::Close,
        }
    }

    fn refuse(&self, out: &mut Timed<'_>, why: &Failure, format: Format) -> Next {
        self.send(out, &document_of(why, format), false)
    }

    /// Who the request is from, checked at once where the check is a token.
    fn way(&self, server: &Server) -> Result<Way, Failure> {
        let proof = auth::proof(&self.head, self.peer, server.auth)?;
        let token = matches!(proof, Proof::Token { .. });
        let mut way = Way::new(proof);
        if token {
            way.ctl().map_err(|why| {
                // To the controller it is this server that shows it; who sent it is known here.
                if matches!(why, CtlError::Refused(_)) {
                    server.note_refused(self.peer, &why);
                }
                Failure::lost(&why, "auth")
            })?;
        }
        Ok(way)
    }
}

impl Server {
    fn respond(&self, reader: &mut BufReader<Timed<'_>>, request: &Request<'_>) -> Next {
        let Some((segments, raw_params)) = http::target(&request.head.target) else {
            return request.refuse(
                reader.get_mut(),
                &Failure::bad("the path cannot be read"),
                Format::Json,
            );
        };
        let query_format = raw_params
            .iter()
            .rev()
            .find(|p| p.0 == "format")
            .map(|p| p.1.as_str());
        let format = match yaml::negotiate(request.head.field("accept"), query_format) {
            Ok(format) => format,
            Err(why) => return request.refuse(reader.get_mut(), &why, Format::Json),
        };
        let params: Vec<(String, String)> =
            raw_params.into_iter().filter(|p| p.0 != "format").collect();
        let method = if request.head_only {
            "GET"
        } else {
            request.head.method.as_str()
        };
        let words: Vec<&str> = segments.iter().map(String::as_str).collect();
        match words[..] {
            ["healthz"] if method == "GET" => {
                return request.send(reader.get_mut(), &plain(200, "HEALTHY"), false);
            }
            ["livez"] if method == "GET" => {
                return request.send(reader.get_mut(), &plain(200, "LIVE"), false);
            }
            ["readyz"] if method == "GET" => {
                return request.send(reader.get_mut(), &self.ready(), false);
            }
            ["openapi" | "openapi.json"] | ["openapi", "v3"] if method == "GET" => {
                return match request.way(self) {
                    Ok(_) => request.send(
                        reader.get_mut(),
                        &formatted(200, openapi::document(), format),
                        false,
                    ),
                    Err(why) => request.refuse(reader.get_mut(), &why, format),
                };
            }
            // A stream has no head alone to give.
            ["events"] if request.head.method == "GET" => {
                let way = request.way(self);
                let stream = way.and_then(|way| events::open(way, &request.head, &params));
                return match stream {
                    Ok(stream) => {
                        // Nothing more is read: the stream ends with the connection.
                        stream.follow(&mut |bytes| {
                            let out = reader.get_mut();
                            out.within(ANSWER);
                            out.write_all(bytes).is_ok()
                        });
                        Next::Close
                    }
                    Err(why) => request.refuse(reader.get_mut(), &why, format),
                };
            }
            _ => {} // exhaustive-ok: URL path segment slice; non-special paths fall through to router
        }
        let (route, args) = match route::find(method, &segments) {
            Found::Route(route, args) => (route, args),
            Found::OtherMethods(methods) => {
                let why = Failure::new(405, "Method Not Allowed", "see Allow", "http");
                let mut response = document_of(&why, format);
                response.fields.push(("Allow", methods.join(", ")));
                return request.send(reader.get_mut(), &response, false);
            }
            Found::Nothing => {
                let why = format!("there is nothing at {}", request.head.target);
                return request.refuse(
                    reader.get_mut(),
                    &Failure::new(404, "Not Found", why, "http"),
                    format,
                );
            }
        };
        let way = match request.way(self) {
            Ok(way) => way,
            Err(why) => return request.refuse(reader.get_mut(), &why, format),
        };
        let (body, _room) = match self.body(reader, request) {
            Ok(body) => body,
            Err(why) => return request.refuse(reader.get_mut(), &why, format),
        };
        let mut call = Call {
            way,
            args,
            params,
            body,
            content_type: request.head.field("content-type").map(str::to_owned),
            warnings: Vec::new(),
            cluster: String::new(),
        };
        let from = match request.peer {
            Peer::Net(address) => address.to_string(),
            Peer::Local(_) => String::new(),
        };
        let response = answer(route, &mut call, &from, format);
        request.send(reader.get_mut(), &response, true)
    }

    /// The body of a request, and the room it takes until it is dropped.
    fn body(
        &self,
        reader: &mut BufReader<Timed<'_>>,
        request: &Request<'_>,
    ) -> Result<(Vec<u8>, Room<'_>), Failure> {
        let too_long = || Failure::new(413, "Content Too Large", "the body is too long", "http");
        let size = match request.framing {
            Framing::Length(n) => usize::try_from(n).ok().filter(|n| *n <= BODY),
            Framing::Chunked => Some(BODY),
        };
        let size = size.ok_or_else(too_long)?;
        let Some(room) = self.room(source(request.peer), size) else {
            let why = "too much is being sent at once; try again later";
            return Err(Failure::new(503, "Service Unavailable", why, "http"));
        };
        if request.has_body && request.head.expects_continue() {
            let out = reader.get_mut();
            out.within(ANSWER);
            // A connection that does not take this much takes nothing.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort 100-Continue; closed socket fails body read next
            let _ = out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        let body = http::read_body(reader, request.framing, BODY).map_err(|why| {
            let cut = || Failure::bad("the body did not arrive");
            unread(&why).unwrap_or_else(cut)
        })?;
        Ok((body, room))
    }
}

/// What to say about a request that could not be read, if anything can be said.
fn unread(why: &http::Error) -> Option<Failure> {
    let (status, description) = match why {
        http::Error::Closed | http::Error::Io(_) => return None,
        http::Error::Bad(what) => (400, *what),
        http::Error::TooLarge { head: true } => (431, "the head of the request is too long"),
        http::Error::TooLarge { head: false } => (413, "the body is too long"),
        http::Error::Unsupported { status, why } => (*status, *why),
    };
    let reason = http::reason(status);
    Some(Failure::new(status, reason, description, "http"))
}

fn plain(status: u16, text: &str) -> Response {
    Response::new(status, "text/plain", text)
}

fn json(status: u16, text: String) -> Response {
    Response::new(status, "application/json", text)
}

fn formatted(status: u16, json_text: String, format: Format) -> Response {
    if format == Format::Yaml
        && let Ok(yaml_text) = yaml::json_to_yaml(&json_text)
    {
        return Response::new(status, Format::Yaml.content_type(), yaml_text);
    }
    json(status, json_text)
}

/// The document that says what failed, where nothing more is known about the request.
fn document_of(why: &Failure, format: Format) -> Response {
    let text = Json::document(|j| {
        j.close(&Closing {
            errors: &why.errors,
            ..Closing::default()
        });
    });
    formatted(why.status, text, format)
}

/// Whether the controller answers this server.
fn answers() -> bool {
    let cred = Cred {
        uid: rustix::process::geteuid().as_raw(),
        gid: rustix::process::getegid().as_raw(),
        groups: Vec::new(),
    };
    let mut way = Way::new(Proof::Kernel(cred));
    let asked = way.ctl().and_then(|c| c.ask(purr_core::view::Query::Ping));
    // A refusal is an answer too.
    matches!(asked, Ok(_) | Err(CtlError::Refused(_)))
}

/// Carries out a request and writes the document.
fn answer(route: &Route, call: &mut Call, from: &str, format: Format) -> Response {
    let who = call.way.who();
    let kind = if route.db {
        "openapi/slurmdbd"
    } else {
        "openapi/slurmctld"
    };
    let close = |j: &mut Json, who: &Who, call: &Call, errors: &[Remark]| {
        j.close(&Closing {
            kind,
            source: from,
            user: &who.user,
            group: &who.group,
            command: &[],
            cluster: &call.cluster,
            errors,
            warnings: &call.warnings,
        });
    };
    let mut failure = None;
    let text = Json::document(|j| match (route.run)(call, j) {
        Ok(()) => close(j, &who, call, &[]),
        Err(why) => failure = Some(why),
    });
    match failure {
        None => formatted(200, text, format),
        Some(why) => {
            let text = Json::document(|j| close(j, &who, call, &why.errors));
            formatted(why.status, text, format)
        }
    }
}

/// Accepts connections until the server is told to stop.
fn accept(server: &Arc<Server>, listeners: &[Listener]) -> io::Result<()> {
    let signals = Signals::watch(&[Signal::INT, Signal::TERM])?;
    let poller = Poller::new()?;
    for (at, listener) in listeners.iter().enumerate() {
        poller.add(listener, at as u64, false)?;
    }
    poller.add(&signals, u64::MAX, false)?;
    let mut ready = Vec::new();
    loop {
        poller.wait(None, &mut ready)?;
        let arrived = signals.take();
        if arrived(Signal::INT) || arrived(Signal::TERM) {
            return Ok(());
        }
        for event in &ready {
            let at = usize::try_from(event.token).unwrap_or(usize::MAX);
            let Some(listener) = listeners.get(at) else {
                continue;
            };
            loop {
                match listener.accept() {
                    Ok(Some((stream, peer))) => server.take_in(stream, peer),
                    Ok(None) => break,
                    Err(e) => {
                        // Out of descriptors, most likely: give it time.
                        crate::complain!("slurmrestd", "cannot accept a connection: {e}");
                        std::thread::sleep(Duration::from_millis(100));
                        break;
                    }
                }
            }
        }
    }
}

fn run(options: &Options) -> Result<(), String> {
    // Each connection takes a descriptor of its own, and one to the controller.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort RLIMIT_NOFILE raise
    let _ = more_descriptors();
    let tls = match (&options.tls_cert, &options.tls_key) {
        (Some(cert), Some(key)) => {
            let mut cfg = Tls13ServerConfig::from_pem_files(cert, key)
                .map_err(|e| format!("cannot load TLS certificate/key: {e}"))?;
            if let Some(client_ca) = &options.tls_client_ca {
                cfg = cfg
                    .with_client_ca_pem_file(client_ca)
                    .map_err(|e| format!("cannot load TLS client CA: {e}"))?;
            }
            Some(Arc::new(cfg))
        }
        _ => None, // exhaustive-ok: options::parse ensures tls_cert and tls_key are set together
    };
    let server = Arc::new(Server::new(options));
    if options.listen.is_empty() {
        let (mut stream, peer) =
            standard_input().map_err(|e| format!("cannot serve standard input: {e}"))?;
        server.converse(&mut stream, &peer);
        return Ok(());
    }
    let mut listeners = Vec::new();
    for listen in &options.listen {
        let bound = bind(listen, tls.as_ref()).map_err(|e| {
            let at = match listen {
                Listen::Unix(path) => path.display().to_string(),
                Listen::Tcp(address) => address.clone(),
                Listen::Https(address) => format!("https://{address}"),
            };
            format!("cannot listen on {at}: {e}")
        })?;
        listeners.push(bound);
    }
    let served = accept(&server, &listeners);
    for listener in &listeners {
        if let Listener::Unix(_, path) = listener {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort Unix socket unlink during shutdown
            let _ = std::fs::remove_file(path);
        }
    }
    served.map_err(|e| e.to_string())
}

/// Serves until told to stop, and returns the exit status.
pub(super) fn serve(options: Options) -> i32 {
    match run(&options) {
        Ok(()) => 0,
        Err(why) => {
            crate::complain!("slurmrestd", "{why}");
            1
        }
    }
}
