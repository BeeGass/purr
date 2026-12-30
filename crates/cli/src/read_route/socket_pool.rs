//! Live TCP HA client pool with `NotLeader` redirect chasing and causal replica reads.
//!
//! Uses [`RedirectTracker`] (`DEFAULT_MAX_HOPS`) for bounded failover and redirect following on
//! writes, and [`ReadEndpointRouter`] for round-robin reads across standby replicas with automatic
//! Primary fallback when a replica is unreachable or returns `StaleReplica`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::Duration;

use purr_net::ha_rpc::MAX_HA_RPC_BYTES;
use purr_net::retry::{DEFAULT_MAX_HOPS, Redirect, RedirectError, RedirectTracker};

/// Magic header matching `purr_ctld::ha::service::HA_CLIENT_MAGIC` (`"PHAC"`).
pub const HA_CLIENT_MAGIC: [u8; 4] = *b"PHAC";

/// Fixed header length: magic(4) + body_len(4).
pub const HA_CLIENT_HEADER: usize = 8;

/// Maximum serialized body length accepted for a client HA frame (16 MiB).
pub const MAX_HA_CLIENT_BYTES: usize = MAX_HA_RPC_BYTES;

const MAX_ADDR_BYTES: usize = 1024;
const MAX_ERROR_BYTES: usize = 4096;
const MAX_ENTRIES: usize = 100_000;
const MAX_POOL_ENDPOINTS: usize = 256;
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(2);

fn is_blank(text: &str) -> bool {
    text.is_empty()
}

fn has_no_endpoints(endpoints: &[&str]) -> bool {
    endpoints.is_empty()
}

/// Receipt returned after a write commits durably on a majority quorum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteReceipt {
    /// Leader election epoch that committed the write.
    pub epoch: u64,
    /// Assigned monotonic global sequence number.
    pub seq: u64,
    /// Socket address of the Primary that accepted the commit.
    pub leader_addr: String,
}

/// One committed log entry returned by a causal read query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryRecord {
    /// Election epoch that originated the entry.
    pub epoch: u64,
    /// Global monotonic sequence number.
    pub seq: u64,
    /// Opaque committed payload bytes.
    pub payload: Vec<u8>,
}

/// Consistent committed snapshot returned by [`HaClientPool::query_read`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadSnapshot {
    /// Election epoch observed on the serving endpoint.
    pub epoch: u64,
    /// Highest applied sequence represented in `entries`.
    pub applied_seq: u64,
    /// Endpoint address that served the read.
    pub endpoint: String,
    /// True when served by a standby read replica rather than the Primary.
    pub served_by_replica: bool,
    /// Committed log entries `1..=applied_seq`.
    pub entries: Vec<EntryRecord>,
}

/// Error returned by [`HaClientPool`] operations.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolError {
    /// No controller or replica endpoints were supplied.
    NoEndpoints,
    /// Redirect chasing failed closed (empty target, stale epoch, loop, or hop limit).
    Redirect(RedirectError),
    /// Network or socket error across all candidate endpoints.
    Io(String),
    /// Malformed or unexpected wire frame received from an endpoint.
    Protocol(String),
    /// Structured error returned by the server.
    Remote {
        /// Stable server error code.
        code: u8,
        /// Server-supplied detail message.
        message: String,
    },
    /// Every reachable endpoint (including Primary) lagged behind `min_seq`.
    Stale {
        /// Required causal barrier sequence.
        min_seq: u64,
        /// Highest applied sequence reported.
        applied_seq: u64,
    },
    /// Request payload exceeded [`MAX_HA_CLIENT_BYTES`].
    TooLarge(usize),
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoEndpoints => f.write_str("no HA controller endpoints configured"),
            Self::Redirect(err) => write!(f, "HA redirect failed: {err}"),
            Self::Io(msg) => write!(f, "HA socket error: {msg}"),
            Self::Protocol(msg) => write!(f, "HA protocol error: {msg}"),
            Self::Remote { code, message } => write!(f, "HA remote error ({code}): {message}"),
            Self::Stale {
                min_seq,
                applied_seq,
            } => write!(
                f,
                "HA cluster stale: applied_seq {applied_seq} < required min_seq {min_seq}"
            ),
            Self::TooLarge(n) => write!(f, "HA write payload too large ({n} bytes)"),
        }
    }
}

impl std::error::Error for PoolError {}

/// Round-robin endpoint router across standby read replicas with Primary fallback.
#[derive(Clone, Debug)]
pub struct ReadEndpointRouter {
    primary: String,
    replicas: Vec<String>,
    next_index: usize,
}

impl ReadEndpointRouter {
    /// Construct a router targeting `primary` with optional standby `replicas`.
    #[must_use]
    pub fn new(primary: impl Into<String>, replicas: Vec<String>) -> Self {
        let primary = primary.into().trim().to_owned();
        let mut seen = BTreeSet::new();
        let mut deduped = Vec::new();
        for ep in replicas {
            let trimmed = ep.trim();
            if !is_blank(trimmed) && seen.insert(trimmed.to_owned()) {
                deduped.push(trimmed.to_owned());
            }
        }
        Self {
            primary,
            replicas: deduped,
            next_index: 0,
        }
    }

    /// Current Primary fallback endpoint.
    #[must_use]
    pub fn primary(&self) -> &str {
        &self.primary
    }

    /// Configured replica endpoints.
    #[must_use]
    pub fn replicas(&self) -> &[String] {
        &self.replicas
    }

    /// Update the Primary address after failover or redirect discovery.
    pub fn set_primary(&mut self, primary: impl Into<String>) {
        let trimmed = primary.into().trim().to_owned();
        if !is_blank(&trimmed) {
            self.primary = trimmed;
        }
    }

    /// Return candidate read order: active replicas rotated round-robin, then Primary last.
    pub fn candidate_order(&mut self) -> Vec<String> {
        let active: Vec<&str> = self
            .replicas
            .iter()
            .map(String::as_str)
            .filter(|ep| *ep != self.primary)
            .collect();
        let mut out = Vec::with_capacity(active.len().saturating_add(1).min(MAX_POOL_ENDPOINTS));
        if !has_no_endpoints(&active) {
            let start = self.next_index % active.len();
            for offset in 0..active.len() {
                if let Some(&ep) = active.get((start + offset) % active.len()) {
                    out.push(ep.to_owned());
                }
            }
            self.next_index = (start + 1) % active.len();
        }
        if !is_blank(&self.primary) {
            out.push(self.primary.clone());
        }
        out
    }
}

/// Persistent TCP client pool for HA writes, redirects, failover, and causal replica reads.
#[derive(Debug)]
pub struct HaClientPool {
    controllers: Vec<String>,
    primary_addr: String,
    router: ReadEndpointRouter,
    conns: BTreeMap<String, TcpStream>,
    last_write_seq: u64,
    observed_epoch: u64,
    io_timeout: Duration,
    max_hops: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClientRequest {
    WriteCommit { payload: Vec<u8> },
    ReadQuery { min_seq: u64 },
    PromoteIfLeaseExpired { now_ms: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClientResponse {
    WriteAck {
        epoch: u64,
        seq: u64,
    },
    NotLeader {
        epoch: u64,
        leader_addr: Option<String>,
    },
    ReadOk {
        epoch: u64,
        applied_seq: u64,
        entries: Vec<EntryRecord>,
    },
    StaleReplica {
        min_seq: u64,
        applied_seq: u64,
        leader_addr: Option<String>,
    },
    PromotionResult {
        promoted: bool,
        epoch: u64,
        role: u8,
        leader_addr: Option<String>,
    },
    StatusOk {
        epoch: u64,
        role: u8,
        applied_seq: u64,
        committed_seq: u64,
        leader_addr: Option<String>,
    },
    Error {
        code: u8,
        message: String,
    },
}

impl HaClientPool {
    /// Build a pool over candidate `controllers` (first is initial Primary) and `read_replicas`.
    ///
    /// # Errors
    ///
    /// Returns [`PoolError::NoEndpoints`] if `controllers` contains no non-empty addresses.
    pub fn new(controllers: Vec<String>, read_replicas: Vec<String>) -> Result<Self, PoolError> {
        let mut seen = BTreeSet::new();
        let mut cleaned = Vec::new();
        for addr in controllers {
            let trimmed = addr.trim();
            if !is_blank(trimmed) && seen.insert(trimmed.to_owned()) {
                cleaned.push(trimmed.to_owned());
            }
        }
        let Some(primary_addr) = cleaned.first().cloned() else {
            return Err(PoolError::NoEndpoints);
        };
        let router = ReadEndpointRouter::new(primary_addr.clone(), read_replicas);
        Ok(Self {
            controllers: cleaned,
            primary_addr,
            router,
            conns: BTreeMap::new(),
            last_write_seq: 0,
            observed_epoch: 0,
            io_timeout: DEFAULT_IO_TIMEOUT,
            max_hops: DEFAULT_MAX_HOPS,
        })
    }

    /// Override per-socket connect, read, and write timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.io_timeout = timeout;
        self
    }

    /// Override maximum `NotLeader` redirect hops (defaults to [`DEFAULT_MAX_HOPS`]).
    #[must_use]
    pub const fn with_max_hops(mut self, max_hops: usize) -> Self {
        self.max_hops = if max_hops == 0 { 1 } else { max_hops };
        self
    }

    /// Highest write sequence acknowledged through this pool (causal read watermark).
    #[must_use]
    pub const fn last_write_seq(&self) -> u64 {
        self.last_write_seq
    }

    /// Highest election epoch observed by this pool.
    #[must_use]
    pub const fn observed_epoch(&self) -> u64 {
        self.observed_epoch
    }

    /// Current suspected Primary socket address.
    #[must_use]
    pub fn primary_addr(&self) -> &str {
        &self.primary_addr
    }

    /// Submit a write payload, following `NotLeader` redirects and failing over across
    /// candidate controllers when the Primary socket drops.
    ///
    /// # Errors
    ///
    /// Returns [`PoolError`] if `payload` exceeds size bounds, redirects fail closed (loop,
    /// stale epoch, or hop exhaustion), or no reachable node commits the write.
    pub fn submit_write(&mut self, payload: &[u8]) -> Result<WriteReceipt, PoolError> {
        if payload.len() > MAX_HA_CLIENT_BYTES {
            return Err(PoolError::TooLarge(payload.len()));
        }
        let req = ClientRequest::WriteCommit {
            payload: payload.to_vec(),
        };
        let mut tracker = RedirectTracker::new(self.primary_addr.clone(), self.max_hops);
        let mut target = self.primary_addr.clone();
        let mut tried = BTreeSet::new();
        let mut last_error: PoolError;

        loop {
            tried.insert(target.clone());
            match self.exchange(&target, &req) {
                Ok(ClientResponse::WriteAck { epoch, seq }) => {
                    self.observed_epoch = self.observed_epoch.max(epoch);
                    self.last_write_seq = self.last_write_seq.max(seq);
                    self.primary_addr.clone_from(&target);
                    self.router.set_primary(target.clone());
                    return Ok(WriteReceipt {
                        epoch,
                        seq,
                        leader_addr: target,
                    });
                }
                Ok(ClientResponse::NotLeader { epoch, leader_addr }) => {
                    if let Some(hint) = leader_addr.filter(|s| !s.trim().is_empty()) {
                        let delay = tracker
                            .follow(&Redirect {
                                epoch,
                                leader_addr: hint.clone(),
                            })
                            .map_err(PoolError::Redirect)?;
                        if !delay.is_zero() {
                            thread::sleep(delay);
                        }
                        target = hint;
                        continue;
                    }
                    last_error = PoolError::Io(format!(
                        "{target} is not leader (epoch {epoch}, leader unknown)"
                    ));
                }
                Ok(ClientResponse::Error { code, message }) => {
                    return Err(PoolError::Remote { code, message });
                }
                Ok(other) => {
                    return Err(PoolError::Protocol(format!(
                        "unexpected write response from {target}: {other:?}"
                    )));
                }
                Err(err) => {
                    self.conns.remove(&target);
                    last_error = err;
                }
            }

            if let Some(next) = self.next_untried_controller(&tried) {
                target = next;
            } else {
                return Err(last_error);
            }
        }
    }

    /// Execute a causal read query across standby replicas (round-robin), falling back to
    /// Primary if replicas are unreachable or return `StaleReplica`.
    ///
    /// When `min_seq` is `None`, uses this pool's [`Self::last_write_seq`] watermark.
    ///
    /// # Errors
    ///
    /// Returns [`PoolError::Stale`] if even the Primary lags behind `min_seq`, or
    /// [`PoolError::Io`] if no endpoint can be reached.
    pub fn query_read(&mut self, min_seq: Option<u64>) -> Result<ReadSnapshot, PoolError> {
        let required_seq = min_seq.unwrap_or(self.last_write_seq);
        let req = ClientRequest::ReadQuery {
            min_seq: required_seq,
        };
        let mut candidates = self.router.candidate_order();
        let mut tried = BTreeSet::new();
        let mut last_error: Option<PoolError> = None;
        let mut last_stale: Option<(u64, u64)> = None;
        let mut idx = 0_usize;

        while idx < candidates.len() {
            let endpoint = candidates[idx].clone();
            idx += 1;
            if !tried.insert(endpoint.clone()) {
                continue;
            }
            let is_replica = endpoint != self.primary_addr;
            match self.exchange(&endpoint, &req) {
                Ok(ClientResponse::ReadOk {
                    epoch,
                    applied_seq,
                    entries,
                }) => {
                    self.observed_epoch = self.observed_epoch.max(epoch);
                    return Ok(ReadSnapshot {
                        epoch,
                        applied_seq,
                        endpoint,
                        served_by_replica: is_replica,
                        entries,
                    });
                }
                Ok(ClientResponse::StaleReplica {
                    min_seq,
                    applied_seq,
                    leader_addr,
                }) => {
                    last_stale = Some((min_seq, applied_seq));
                    if let Some(hint) = leader_addr.filter(|s| !s.trim().is_empty())
                        && !tried.contains(&hint)
                        && !candidates.contains(&hint)
                    {
                        candidates.push(hint);
                    }
                }
                Ok(ClientResponse::Error { code, message }) => {
                    last_error = Some(PoolError::Remote { code, message });
                }
                Ok(other) => {
                    last_error = Some(PoolError::Protocol(format!(
                        "unexpected read response from {endpoint}: {other:?}"
                    )));
                }
                Err(err) => {
                    self.conns.remove(&endpoint);
                    last_error = Some(err);
                }
            }
        }

        if let Some((min_seq, applied_seq)) = last_stale {
            return Err(PoolError::Stale {
                min_seq,
                applied_seq,
            });
        }
        Err(last_error
            .unwrap_or_else(|| PoolError::Io("no HA read endpoints reachable".to_owned())))
    }

    /// Ask `endpoint` to attempt lease-expiry promotion at `now_ms`.
    ///
    /// Returns `(promoted, epoch, leader_addr)`.
    ///
    /// # Errors
    ///
    /// Returns [`PoolError`] if connecting to `endpoint` or decoding its reply fails.
    pub fn trigger_promote(
        &mut self,
        endpoint: &str,
        now_ms: u64,
    ) -> Result<(bool, u64, Option<String>), PoolError> {
        let req = ClientRequest::PromoteIfLeaseExpired { now_ms };
        match self.exchange(endpoint, &req)? {
            ClientResponse::PromotionResult {
                promoted,
                epoch,
                role: _,
                leader_addr,
            } => {
                self.observed_epoch = self.observed_epoch.max(epoch);
                Ok((promoted, epoch, leader_addr))
            }
            ClientResponse::Error { code, message } => Err(PoolError::Remote { code, message }),
            other => Err(PoolError::Protocol(format!(
                "unexpected promotion response: {other:?}"
            ))),
        }
    }

    fn next_untried_controller(&self, tried: &BTreeSet<String>) -> Option<String> {
        self.controllers
            .iter()
            .find(|addr| !tried.contains(*addr))
            .cloned()
    }

    fn exchange(
        &mut self,
        endpoint: &str,
        req: &ClientRequest,
    ) -> Result<ClientResponse, PoolError> {
        let mut frame = Vec::new();
        encode_request(req, &mut frame)?;

        // Try persistent connection first; reconnect once if a cached socket was reset.
        let had_cached = self.conns.contains_key(endpoint);
        for attempt in 0..2 {
            if !self.conns.contains_key(endpoint) {
                let sock_addr: SocketAddr = endpoint
                    .parse()
                    .map_err(|e| PoolError::Io(format!("invalid endpoint '{endpoint}': {e}")))?;
                let conn = TcpStream::connect_timeout(&sock_addr, self.io_timeout)
                    .map_err(|e| PoolError::Io(format!("connect {endpoint}: {e}")))?;
                conn.set_nodelay(true)
                    .map_err(|e| PoolError::Io(format!("set_nodelay {endpoint}: {e}")))?;
                conn.set_read_timeout(Some(self.io_timeout))
                    .map_err(|e| PoolError::Io(format!("set_read_timeout {endpoint}: {e}")))?;
                conn.set_write_timeout(Some(self.io_timeout))
                    .map_err(|e| PoolError::Io(format!("set_write_timeout {endpoint}: {e}")))?;
                self.conns.insert(endpoint.to_owned(), conn);
            }
            let Some(stream) = self.conns.get_mut(endpoint) else {
                return Err(PoolError::Io(format!(
                    "missing connection entry for {endpoint}"
                )));
            };

            let send_res = stream
                .write_all(&frame)
                .and_then(|()| stream.flush())
                .and_then(|()| read_response_frame(stream));
            match send_res {
                Ok(raw) => return decode_response(&raw),
                Err(err) => {
                    self.conns.remove(endpoint);
                    if attempt == 0 && had_cached {
                        continue;
                    }
                    return Err(PoolError::Io(format!("rpc {endpoint}: {err}")));
                }
            }
        }
        Err(PoolError::Io(format!("rpc {endpoint}: exhausted retries")))
    }
}

fn read_response_frame(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut head = [0_u8; HA_CLIENT_HEADER];
    stream.read_exact(&mut head)?;
    if head[..4] != HA_CLIENT_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad HA client magic",
        ));
    }
    let len_bytes: [u8; 4] = head[4..8]
        .try_into()
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    let body_len = u32::from_le_bytes(len_bytes) as usize;
    if body_len > MAX_HA_CLIENT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("HA client response too large ({body_len} bytes)"),
        ));
    }
    let total = HA_CLIENT_HEADER
        .checked_add(body_len)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    let mut buf = Vec::with_capacity(total.min(HA_CLIENT_HEADER + MAX_HA_CLIENT_BYTES));
    buf.extend_from_slice(&head);
    buf.resize(total, 0);
    stream.read_exact(&mut buf[HA_CLIENT_HEADER..])?;
    Ok(buf)
}

fn encode_request(req: &ClientRequest, out: &mut Vec<u8>) -> Result<(), PoolError> {
    let mut body = Vec::new();
    match req {
        ClientRequest::WriteCommit { payload } => {
            if payload.len() > MAX_HA_CLIENT_BYTES {
                return Err(PoolError::TooLarge(payload.len()));
            }
            body.push(1);
            let len =
                u32::try_from(payload.len()).map_err(|_| PoolError::TooLarge(payload.len()))?;
            body.extend_from_slice(&len.to_le_bytes());
            body.extend_from_slice(payload);
        }
        ClientRequest::ReadQuery { min_seq } => {
            body.push(2);
            body.extend_from_slice(&min_seq.to_le_bytes());
        }
        ClientRequest::PromoteIfLeaseExpired { now_ms } => {
            body.push(3);
            body.extend_from_slice(&now_ms.to_le_bytes());
        }
    }
    if body.len() > MAX_HA_CLIENT_BYTES {
        return Err(PoolError::TooLarge(body.len()));
    }
    let len = u32::try_from(body.len()).map_err(|_| PoolError::TooLarge(body.len()))?;
    out.clear();
    out.reserve(HA_CLIENT_HEADER + body.len().min(MAX_HA_CLIENT_BYTES));
    out.extend_from_slice(&HA_CLIENT_MAGIC);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    Ok(())
}

fn decode_response(frame: &[u8]) -> Result<ClientResponse, PoolError> {
    if frame.len() < HA_CLIENT_HEADER {
        return Err(PoolError::Protocol(
            "truncated HA response header".to_owned(),
        ));
    }
    if frame[..4] != HA_CLIENT_MAGIC {
        return Err(PoolError::Protocol("bad HA response magic".to_owned()));
    }
    let len_bytes: [u8; 4] = frame[4..8]
        .try_into()
        .map_err(|_| PoolError::Protocol("truncated HA response length".to_owned()))?;
    let body_len = u32::from_le_bytes(len_bytes) as usize;
    if body_len > MAX_HA_CLIENT_BYTES {
        return Err(PoolError::TooLarge(body_len));
    }
    let end = HA_CLIENT_HEADER
        .checked_add(body_len)
        .ok_or(PoolError::TooLarge(body_len))?;
    if frame.len() != end {
        return Err(PoolError::Protocol("truncated HA response body".to_owned()));
    }
    let body = &frame[HA_CLIENT_HEADER..end];
    let Some((&tag, mut cursor)) = body.split_first() else {
        return Err(PoolError::Protocol("empty HA response body".to_owned()));
    };
    let resp = match tag {
        1 => ClientResponse::WriteAck {
            epoch: read_u64(&mut cursor)?,
            seq: read_u64(&mut cursor)?,
        },
        2 => ClientResponse::NotLeader {
            epoch: read_u64(&mut cursor)?,
            leader_addr: read_opt_string(&mut cursor, MAX_ADDR_BYTES)?,
        },
        3 => {
            let epoch = read_u64(&mut cursor)?;
            let applied_seq = read_u64(&mut cursor)?;
            let count = read_u32(&mut cursor)? as usize;
            if count > MAX_ENTRIES {
                return Err(PoolError::TooLarge(count));
            }
            let mut entries = Vec::with_capacity(count.min(MAX_ENTRIES));
            for _ in 0..count {
                entries.push(EntryRecord {
                    epoch: read_u64(&mut cursor)?,
                    seq: read_u64(&mut cursor)?,
                    payload: read_bytes(&mut cursor, MAX_HA_CLIENT_BYTES)?,
                });
            }
            ClientResponse::ReadOk {
                epoch,
                applied_seq,
                entries,
            }
        }
        4 => ClientResponse::StaleReplica {
            min_seq: read_u64(&mut cursor)?,
            applied_seq: read_u64(&mut cursor)?,
            leader_addr: read_opt_string(&mut cursor, MAX_ADDR_BYTES)?,
        },
        5 => ClientResponse::PromotionResult {
            promoted: read_u8(&mut cursor)? != 0,
            epoch: read_u64(&mut cursor)?,
            role: read_u8(&mut cursor)?,
            leader_addr: read_opt_string(&mut cursor, MAX_ADDR_BYTES)?,
        },
        6 => ClientResponse::StatusOk {
            epoch: read_u64(&mut cursor)?,
            role: read_u8(&mut cursor)?,
            applied_seq: read_u64(&mut cursor)?,
            committed_seq: read_u64(&mut cursor)?,
            leader_addr: read_opt_string(&mut cursor, MAX_ADDR_BYTES)?,
        },
        7 => ClientResponse::Error {
            code: read_u8(&mut cursor)?,
            message: read_string(&mut cursor, MAX_ERROR_BYTES)?,
        },
        _ => return Err(PoolError::Protocol(format!("unknown response tag {tag}"))),
    };
    if !cursor.is_empty() {
        return Err(PoolError::Protocol(
            "trailing bytes in HA response".to_owned(),
        ));
    }
    Ok(resp)
}

fn read_u8(cursor: &mut &[u8]) -> Result<u8, PoolError> {
    let Some((&b, rest)) = cursor.split_first() else {
        return Err(PoolError::Protocol("truncated u8".to_owned()));
    };
    *cursor = rest;
    Ok(b)
}

fn read_u32(cursor: &mut &[u8]) -> Result<u32, PoolError> {
    if cursor.len() < 4 {
        return Err(PoolError::Protocol("truncated u32".to_owned()));
    }
    let (head, rest) = cursor.split_at(4);
    let raw: [u8; 4] = head
        .try_into()
        .map_err(|_| PoolError::Protocol("truncated u32".to_owned()))?;
    *cursor = rest;
    Ok(u32::from_le_bytes(raw))
}

fn read_u64(cursor: &mut &[u8]) -> Result<u64, PoolError> {
    if cursor.len() < 8 {
        return Err(PoolError::Protocol("truncated u64".to_owned()));
    }
    let (head, rest) = cursor.split_at(8);
    let raw: [u8; 8] = head
        .try_into()
        .map_err(|_| PoolError::Protocol("truncated u64".to_owned()))?;
    *cursor = rest;
    Ok(u64::from_le_bytes(raw))
}

fn read_bytes(cursor: &mut &[u8], max_len: usize) -> Result<Vec<u8>, PoolError> {
    let len = read_u32(cursor)? as usize;
    if len > max_len {
        return Err(PoolError::TooLarge(len));
    }
    if cursor.len() < len {
        return Err(PoolError::Protocol("truncated byte slice".to_owned()));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    Ok(head.to_vec())
}

fn read_string(cursor: &mut &[u8], max_len: usize) -> Result<String, PoolError> {
    let bytes = read_bytes(cursor, max_len)?;
    String::from_utf8(bytes).map_err(|_| PoolError::Protocol("invalid UTF-8 string".to_owned()))
}

fn read_opt_string(cursor: &mut &[u8], max_len: usize) -> Result<Option<String>, PoolError> {
    match read_u8(cursor)? {
        0 => Ok(None),
        1 => Ok(Some(read_string(cursor, max_len)?)),
        _ => Err(PoolError::Protocol("invalid option tag".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn write_mock_response(stream: &mut TcpStream, tag: u8, body: &[u8]) -> std::io::Result<()> {
        let len = u32::try_from(1 + body.len()).unwrap_or(0);
        stream.write_all(&HA_CLIENT_MAGIC)?;
        stream.write_all(&len.to_le_bytes())?;
        stream.write_all(&[tag])?;
        stream.write_all(body)?;
        stream.flush()
    }

    fn read_mock_request(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
        let mut head = [0_u8; HA_CLIENT_HEADER];
        stream.read_exact(&mut head)?;
        let len_bytes: [u8; 4] = head[4..8]
            .try_into()
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
        let len = u32::from_le_bytes(len_bytes) as usize;
        let mut body = vec![0_u8; len];
        stream.read_exact(&mut body)?;
        Ok(body)
    }

    #[test]
    fn router_rotates_replicas_and_falls_back_to_primary() {
        let mut router = ReadEndpointRouter::new(
            "p:6817",
            vec!["r1:6820".into(), "r2:6820".into(), "r1:6820".into()],
        );
        assert_eq!(
            router.candidate_order(),
            vec!["r1:6820", "r2:6820", "p:6817"]
        );
        assert_eq!(
            router.candidate_order(),
            vec!["r2:6820", "r1:6820", "p:6817"]
        );
        router.set_primary("r1:6820");
        assert_eq!(router.candidate_order(), vec!["r2:6820", "r1:6820"]);
    }

    #[test]
    fn pool_rejects_redirect_loop_and_falls_back_on_stale_replica()
    -> Result<(), Box<dyn std::error::Error>> {
        // Spawn a mock server returning a self/two-node redirect loop.
        let l_a = TcpListener::bind("127.0.0.1:0")?;
        let l_b = TcpListener::bind("127.0.0.1:0")?;
        let a_addr = l_a.local_addr()?.to_string();
        let b_addr = l_b.local_addr()?.to_string();

        let b_for_a = b_addr.clone();
        let t_a = thread::spawn(move || -> std::io::Result<()> {
            let (mut s, _) = l_a.accept()?;
            let _req = read_mock_request(&mut s)?;
            let mut payload = Vec::new();
            payload.extend_from_slice(&2_u64.to_le_bytes());
            payload.push(1);
            let len = u32::try_from(b_for_a.len()).unwrap_or(0);
            payload.extend_from_slice(&len.to_le_bytes());
            payload.extend_from_slice(b_for_a.as_bytes());
            write_mock_response(&mut s, 2, &payload)
        });
        let a_for_b = a_addr.clone();
        let t_b = thread::spawn(move || -> std::io::Result<()> {
            let (mut s, _) = l_b.accept()?;
            let _req = read_mock_request(&mut s)?;
            let mut payload = Vec::new();
            payload.extend_from_slice(&2_u64.to_le_bytes());
            payload.push(1);
            let len = u32::try_from(a_for_b.len()).unwrap_or(0);
            payload.extend_from_slice(&len.to_le_bytes());
            payload.extend_from_slice(a_for_b.as_bytes());
            write_mock_response(&mut s, 2, &payload)
        });

        let mut pool = HaClientPool::new(vec![a_addr.clone(), b_addr], Vec::new())?;
        let err = pool.submit_write(b"loop-test");
        assert!(matches!(
            err,
            Err(PoolError::Redirect(RedirectError::LoopDetected(ref target))) if target == &a_addr
        ));
        let _res_a = t_a.join();
        let _res_b = t_b.join();

        // Spawn stale replica + up-to-date Primary.
        let l_rep = TcpListener::bind("127.0.0.1:0")?;
        let l_pri = TcpListener::bind("127.0.0.1:0")?;
        let rep_addr = l_rep.local_addr()?.to_string();
        let pri_addr = l_pri.local_addr()?.to_string();

        let pri_hint = pri_addr.clone();
        let t_rep = thread::spawn(move || -> std::io::Result<()> {
            let (mut s, _) = l_rep.accept()?;
            let _req = read_mock_request(&mut s)?;
            let mut payload = Vec::new();
            payload.extend_from_slice(&5_u64.to_le_bytes());
            payload.extend_from_slice(&3_u64.to_le_bytes());
            payload.push(1);
            let len = u32::try_from(pri_hint.len()).unwrap_or(0);
            payload.extend_from_slice(&len.to_le_bytes());
            payload.extend_from_slice(pri_hint.as_bytes());
            write_mock_response(&mut s, 4, &payload)
        });
        let t_pri = thread::spawn(move || -> std::io::Result<()> {
            let (mut s, _) = l_pri.accept()?;
            let _req = read_mock_request(&mut s)?;
            let mut payload = Vec::new();
            payload.extend_from_slice(&1_u64.to_le_bytes()); // epoch
            payload.extend_from_slice(&5_u64.to_le_bytes()); // applied_seq
            payload.extend_from_slice(&0_u32.to_le_bytes()); // entries count
            write_mock_response(&mut s, 3, &payload)
        });

        let mut rpool = HaClientPool::new(vec![pri_addr.clone()], vec![rep_addr])?;
        let snap = rpool.query_read(Some(5))?;
        assert!(!snap.served_by_replica);
        assert_eq!(snap.endpoint, pri_addr);
        assert_eq!(snap.applied_seq, 5);
        let _res_rep = t_rep.join();
        let _res_pri = t_pri.join();
        Ok(())
    }
}
