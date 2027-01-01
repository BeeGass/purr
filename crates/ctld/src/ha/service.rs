//! Live TCP HA replication, leader-election watchdog, and `ReadReplica` socket service.
//!
//! Binds a TCP listener speaking two framed protocols:
//! - Authenticated peer-to-peer [`HaRpc`] frames (`PHAR` magic + SHA-256 keyed MAC via
//!   [`encode_frame`] and [`decode_frame`]) carrying WAL replication entries
//!   ([`HaWalEnvelope`]), leader heartbeats, election vote requests, and snapshot catch-up.
//! - Client request/response frames (`PHAC` magic) supporting `WriteCommit`, causal
//!   `ReadQuery { min_seq }`, `PromoteIfLeaseExpired { now_ms }`, and `Status`.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use purr_core::state::State;
use purr_net::ha_rpc::{
    HA_RPC_HEADER, HA_RPC_MAGIC, HaRpc, MAX_HA_RPC_BYTES, MAX_SNAPSHOT_CHUNK, decode_frame,
    encode_frame,
};
use purr_store::ha::{EpochCursor, HA_WAL_MAGIC, HaWalEnvelope, QuorumTracker};

use crate::ha::runtime::{ElectionRuntime, HaAction};
use crate::ha::{HaRole, VoteReply, VoteRequest};
use crate::replica::{ReadReplica, ReplicaError};

/// Magic header for client HA request/response frames (`"PHAC"`).
pub const HA_CLIENT_MAGIC: [u8; 4] = *b"PHAC";

/// Fixed header length for client frames: magic(4) + body_len(4).
pub const HA_CLIENT_HEADER: usize = 8;

/// Maximum serialized body length accepted for a client HA frame (16 MiB).
pub const MAX_HA_CLIENT_BYTES: usize = MAX_HA_RPC_BYTES;

/// Error code returned when a peer frame fails MAC authentication.
pub const ERR_UNAUTHORIZED: u8 = 1;
/// Error code returned when a frame is malformed.
pub const ERR_MALFORMED: u8 = 2;
/// Error code returned when a Primary cannot achieve quorum replication.
pub const ERR_NO_QUORUM: u8 = 3;
/// Error code returned when a Primary lease expired before committing.
pub const ERR_LEASE_EXPIRED: u8 = 4;
/// Error code returned when a payload exceeds frame size limits.
pub const ERR_TOO_LARGE: u8 = 5;

const LEADER_BEACON_MAGIC: [u8; 4] = *b"PHLB";
const VOTE_REQUEST_MAGIC: [u8; 4] = *b"PHVR";
const SNAPSHOT_MAGIC: [u8; 4] = *b"PHSN";

const MAX_ADDR_BYTES: usize = 1024;
const MAX_ERROR_BYTES: usize = 4096;
const MAX_ENTRIES: usize = 100_000;
const MAX_PREALLOC_BYTES: usize = MAX_HA_CLIENT_BYTES;
const MAX_ACTIVE_CONNS: usize = 128;

const PEER_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const PEER_IO_TIMEOUT: Duration = Duration::from_millis(500);
const SERVER_READ_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_MID_FRAME_IDLE_TICKS: u32 = 15;

const ROLE_STANDBY: u8 = 0;
const ROLE_CANDIDATE: u8 = 1;
const ROLE_LEADER: u8 = 2;

/// Peer controller or read-replica endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerEndpoint {
    /// Unique peer identifier.
    pub id: String,
    /// Reachable `host:port` TCP address.
    pub addr: String,
}

/// One committed replicated log entry exposed to causal read queries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedEntry {
    /// Election epoch that originated the entry.
    pub epoch: u64,
    /// Global monotonic sequence number.
    pub seq: u64,
    /// Opaque committed payload bytes.
    pub payload: Vec<u8>,
}

/// Reason a write commit request was refused by a node.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteRejected {
    /// Node is currently a standby or candidate rather than the active Primary.
    NotLeader {
        /// Node's current observed epoch.
        epoch: u64,
        /// Known Primary socket address, if learned.
        leader_addr: Option<String>,
    },
    /// Primary could not collect a majority quorum of durable acknowledgements.
    NoQuorum {
        /// Current election epoch.
        epoch: u64,
        /// Acknowledgements collected (including self).
        acked: usize,
        /// Majority quorum required.
        needed: usize,
    },
    /// Primary leader lease expired before committing.
    LeaseExpired {
        /// Current election epoch.
        epoch: u64,
    },
    /// Payload exceeded [`MAX_HA_CLIENT_BYTES`].
    TooLarge(usize),
}

impl fmt::Display for WriteRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLeader { epoch, leader_addr } => match leader_addr {
                Some(addr) => write!(f, "not leader at epoch {epoch}; leader is {addr}"),
                None => write!(f, "not leader at epoch {epoch}; leader unknown"),
            },
            Self::NoQuorum {
                epoch,
                acked,
                needed,
            } => write!(
                f,
                "no quorum at epoch {epoch}: {acked} acks < {needed} required"
            ),
            Self::LeaseExpired { epoch } => {
                write!(f, "leader lease expired at epoch {epoch}")
            }
            Self::TooLarge(n) => write!(f, "write payload too large ({n} bytes)"),
        }
    }
}

impl std::error::Error for WriteRejected {}

/// Error returned when encoding or decoding client HA wire frames.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaWireError {
    /// Frame was truncated before all declared bytes arrived.
    Truncated,
    /// Leading frame magic did not match [`HA_CLIENT_MAGIC`].
    BadMagic,
    /// Body or nested field exceeded configured bounds.
    TooLarge(usize),
    /// Frame tag, UTF-8 text, or trailing bytes were malformed.
    Malformed,
}

impl fmt::Display for HaWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated HA client frame"),
            Self::BadMagic => f.write_str("bad HA client magic"),
            Self::TooLarge(n) => write!(f, "HA client frame too large ({n} bytes)"),
            Self::Malformed => f.write_str("malformed HA client frame"),
        }
    }
}

impl std::error::Error for HaWireError {}

/// Request sent by a client over the live HA TCP socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientHaRequest {
    /// Append and quorum-commit `payload` on the active Primary.
    WriteCommit {
        /// Opaque command payload bytes.
        payload: Vec<u8>,
    },
    /// Read committed state once `applied_seq >= min_seq`.
    ReadQuery {
        /// Minimum committed sequence required for causal visibility.
        min_seq: u64,
    },
    /// Attempt promotion to Primary if leader contact expired at `now_ms`.
    PromoteIfLeaseExpired {
        /// Caller-supplied monotonic/epoch timestamp in milliseconds.
        now_ms: u64,
    },
    /// Return the node's current election role, epoch, and sequence watermarks.
    Status,
}

/// Response returned to a client over the live HA TCP socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientHaResponse {
    /// Write committed durably on a majority quorum.
    WriteAck {
        /// Epoch of the committing Primary.
        epoch: u64,
        /// Assigned monotonic sequence number.
        seq: u64,
    },
    /// Request targeted a non-leader node; redirect to `leader_addr` if known.
    NotLeader {
        /// Current observed epoch on this node.
        epoch: u64,
        /// Known Primary socket address, if any.
        leader_addr: Option<String>,
    },
    /// Causal read satisfied at `applied_seq >= min_seq`.
    ReadOk {
        /// Current observed epoch.
        epoch: u64,
        /// Highest applied committed sequence included in `entries`.
        applied_seq: u64,
        /// Committed log entries `1..=applied_seq`.
        entries: Vec<CommittedEntry>,
    },
    /// Replica lagged behind `min_seq` after the bounded wait window.
    StaleReplica {
        /// Barrier requested by the caller.
        min_seq: u64,
        /// Replica's applied sequence when the wait expired.
        applied_seq: u64,
        /// Known Primary socket address for fallback, if any.
        leader_addr: Option<String>,
    },
    /// Result of a `PromoteIfLeaseExpired` request.
    PromotionResult {
        /// True if this node promoted itself to Primary.
        promoted: bool,
        /// Node's epoch after handling the promotion request.
        epoch: u64,
        /// Node's role after handling the promotion request.
        role: HaRole,
        /// Known Primary socket address after the request.
        leader_addr: Option<String>,
    },
    /// Node health and sequence status snapshot.
    StatusOk {
        /// Current observed epoch.
        epoch: u64,
        /// Current role.
        role: HaRole,
        /// Highest sequence published to the local [`ReadReplica`].
        applied_seq: u64,
        /// Highest sequence known committed.
        committed_seq: u64,
        /// Known Primary socket address, if any.
        leader_addr: Option<String>,
    },
    /// Structured error response.
    Error {
        /// Stable error code (`ERR_*`).
        code: u8,
        /// Human-readable error detail.
        message: String,
    },
}

/// Election promotion policy for a standby [`HaReplicaNode`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HaPromotionPolicy {
    /// Remain a non-promoting read replica unless forced directly.
    #[default]
    FollowerOnly,
    /// Allow explicit promotion requests after lease expiry, without background campaigning.
    Manual,
    /// Automatically campaign for leadership when the watchdog detects lease expiry.
    Automatic,
}

/// Configuration for starting one live [`HaReplicaNode`].
// EXHAUSTIVE-CLOSED-DOMAIN: cluster node socket configuration
#[derive(Clone, Debug)]
pub struct HaNodeConfig {
    /// Unique identifier for this node.
    pub id: String,
    /// Local TCP bind address (e.g., `127.0.0.1:0`).
    pub bind_addr: String,
    /// Peer controller and replica endpoints (excluding self).
    pub peers: Vec<PeerEndpoint>,
    /// Shared MAC secret key authenticating peer `HaRpc` frames.
    pub mac_key: Vec<u8>,
    /// Leader lease duration in milliseconds.
    pub lease_ms: u64,
    /// Leader heartbeat interval in milliseconds.
    pub heartbeat_ms: u64,
    /// Bounded wait in milliseconds for `ReadQuery { min_seq }` catch-up before returning stale.
    pub read_wait_ms: u64,
    /// Start immediately as epoch-1 Primary when true.
    pub initial_leader: bool,
    /// Election promotion policy for standby operation.
    pub promotion_policy: HaPromotionPolicy,
    /// Total voting members (defaults to `peers.len() + 1` when `0`).
    pub total_voters: usize,
}

#[derive(Clone, Debug)]
struct InternalEntry {
    epoch: u64,
    term_index: u64,
    seq: u64,
    payload: Vec<u8>,
}

/// Live in-memory HA consensus, WAL cursor, quorum tracker, and [`ReadReplica`] state.
pub struct HaClusterRuntime {
    id: String,
    listen_addr: String,
    election: ElectionRuntime,
    cursor: EpochCursor,
    quorum: QuorumTracker,
    replica: ReadReplica,
    log: Vec<InternalEntry>,
    committed_seq: u64,
    applied_seq: u64,
    term_index: u64,
    leader_addr: Option<String>,
    lease_ms: u64,
    heartbeat_ms: u64,
    last_contact_ms: u64,
    last_heartbeat_sent_ms: u64,
    snapshot_buf: Vec<u8>,
    snapshot_expected_offset: u64,
    snapshot_seq: u64,
}

impl HaClusterRuntime {
    /// Bound socket address of this HA controller node.
    #[must_use]
    pub fn listen_addr(&self) -> &str {
        &self.listen_addr
    }

    /// Construct a runtime from `config` and the node's bound `listen_addr`.
    #[must_use]
    pub fn new(config: &HaNodeConfig, listen_addr: String) -> Self {
        let now = Instant::now();
        let now_ms = now_epoch_ms();
        let lease_ms = config.lease_ms.max(50);
        let heartbeat_ms = config
            .heartbeat_ms
            .clamp(10, lease_ms.saturating_sub(1).max(10));
        let voters = if config.total_voters == 0 {
            config.peers.len() + 1
        } else {
            config.total_voters.max(1)
        };
        let lease_dur = Duration::from_millis(lease_ms);
        let hb_dur = Duration::from_millis(heartbeat_ms);
        let mut election =
            ElectionRuntime::new(config.id.clone(), voters, lease_dur, hb_dur, lease_dur, now);
        let mut leader_addr = None;
        if config.initial_leader {
            election.state.epoch = 1;
            if election.on_heartbeat(1, &config.id, now) {
                election.state.role = HaRole::Leader;
                election.state.leader = Some(config.id.clone());
                leader_addr = Some(listen_addr.clone());
            }
        }

        Self {
            id: config.id.clone(),
            listen_addr,
            election,
            cursor: EpochCursor::default(),
            quorum: QuorumTracker::new(voters),
            replica: ReadReplica::default(),
            log: Vec::new(),
            committed_seq: 0,
            applied_seq: 0,
            term_index: 0,
            leader_addr,
            lease_ms,
            heartbeat_ms,
            last_contact_ms: now_ms,
            last_heartbeat_sent_ms: 0,
            snapshot_buf: Vec::new(),
            snapshot_expected_offset: 0,
            snapshot_seq: 0,
        }
    }

    /// Current leader election epoch.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.election.state.epoch
    }

    /// Current HA role.
    #[must_use]
    pub const fn role(&self) -> HaRole {
        self.election.state.role
    }

    /// Strict majority quorum count.
    #[must_use]
    pub const fn quorum(&self) -> usize {
        self.election.state.quorum()
    }

    /// Highest sequence present in the local log (committed or pending).
    #[must_use]
    pub fn last_log_seq(&self) -> u64 {
        self.log.last().map_or(0, |e| e.seq)
    }

    /// Highest sequence known committed.
    #[must_use]
    pub const fn committed_seq(&self) -> u64 {
        self.committed_seq
    }

    /// Highest sequence published to the local [`ReadReplica`].
    #[must_use]
    pub const fn applied_seq(&self) -> u64 {
        self.applied_seq
    }

    /// Known leader socket address, if learned.
    #[must_use]
    pub fn leader_addr(&self) -> Option<String> {
        self.leader_addr.clone()
    }

    /// Check whether the local [`ReadReplica`] satisfies `min_seq` and return committed entries.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicaError`] if the replica has no snapshot yet (when `min_seq > 0`) or lags
    /// behind `min_seq`.
    pub fn query_read(
        &mut self,
        min_seq: u64,
    ) -> Result<(u64, u64, Vec<CommittedEntry>), ReplicaError> {
        match self.replica.query(min_seq, |_st, seq| seq) {
            Ok((seq, _)) => Ok((self.epoch(), seq, self.entries_up_to(seq))),
            Err(ReplicaError::NotReady) if min_seq == 0 && self.applied_seq == 0 => {
                Ok((self.epoch(), 0, Vec::new()))
            }
            Err(err) => Err(err),
        }
    }

    fn entries_up_to(&self, seq: u64) -> Vec<CommittedEntry> {
        let count = self.log.iter().take_while(|e| e.seq <= seq).count();
        let mut out = Vec::with_capacity(count.min(MAX_ENTRIES));
        for entry in &self.log {
            if entry.seq > seq {
                break;
            }
            out.push(CommittedEntry {
                epoch: entry.epoch,
                seq: entry.seq,
                payload: entry.payload.clone(),
            });
        }
        out
    }

    fn advance_committed(&mut self, target: u64) {
        let clamped = target.min(self.last_log_seq());
        if clamped > self.committed_seq {
            self.committed_seq = clamped;
        }
        if self.committed_seq > self.applied_seq {
            self.applied_seq = self.committed_seq;
            let _published = self
                .replica
                .publish(self.applied_seq, Arc::new(State::default()));
        }
    }

    fn step_down_to(&mut self, new_epoch: u64, leader_addr: Option<String>) {
        if new_epoch > self.election.state.epoch {
            self.term_index = 0;
        }
        self.election.state.step_down(new_epoch, None);
        if leader_addr.is_some() {
            self.leader_addr = leader_addr;
        }
    }

    fn renew_lease(&mut self, now: Instant, now_ms: u64) {
        let epoch = self.election.state.epoch;
        let id = self.id.clone();
        // Keep election lease active while preserving Leader role.
        if self.election.state.role == HaRole::Leader {
            let _accepted = self.election.on_heartbeat(epoch, &id, now);
            self.election.state.role = HaRole::Leader;
            self.election.state.leader = Some(id);
            self.last_contact_ms = now_ms;
            self.last_heartbeat_sent_ms = now_ms;
        }
    }

    fn begin_write(
        &mut self,
        payload: Vec<u8>,
        now: Instant,
    ) -> Result<(u64, u64, u64, u64, Vec<u8>), WriteRejected> {
        if payload.len() > MAX_HA_CLIENT_BYTES {
            return Err(WriteRejected::TooLarge(payload.len()));
        }
        let epoch = self.election.state.epoch;
        if self.election.state.role != HaRole::Leader {
            return Err(WriteRejected::NotLeader {
                epoch,
                leader_addr: self.leader_addr.clone(),
            });
        }
        if !self.election.state.holds_lease(now) && self.quorum() > 1 {
            return Err(WriteRejected::LeaseExpired { epoch });
        }
        let next_seq = self.last_log_seq().saturating_add(1);
        let next_term_index = self.term_index.saturating_add(1);
        let env = HaWalEnvelope {
            epoch,
            term_index: next_term_index,
            seq: next_seq,
            payload: payload.clone(),
        };
        if self.cursor.accept(&env).is_err() {
            return Err(WriteRejected::LeaseExpired { epoch });
        }
        let wire_env = env.encode();
        self.term_index = next_term_index;
        self.log.push(InternalEntry {
            epoch,
            term_index: next_term_index,
            seq: next_seq,
            payload,
        });
        self.quorum.record_ack(self.id.clone(), next_seq);
        Ok((
            epoch,
            next_term_index,
            next_seq,
            self.committed_seq,
            wire_env,
        ))
    }

    fn finish_write(
        &mut self,
        epoch: u64,
        seq: u64,
        acked_peers: &[String],
        now: Instant,
    ) -> Result<(), WriteRejected> {
        if self.election.state.epoch != epoch || self.election.state.role != HaRole::Leader {
            return Err(WriteRejected::NotLeader {
                epoch: self.election.state.epoch,
                leader_addr: self.leader_addr.clone(),
            });
        }
        for peer in acked_peers {
            self.quorum.record_ack(peer.clone(), seq);
        }
        let acked = 1 + acked_peers.len();
        let needed = self.quorum();
        if self.quorum.committed_seq() < seq || acked < needed {
            return Err(WriteRejected::NoQuorum {
                epoch,
                acked,
                needed,
            });
        }
        self.advance_committed(seq);
        self.renew_lease(now, now_epoch_ms());
        Ok(())
    }

    fn handle_append_wal(&mut self, epoch: u64, leader_commit: u64, env_bytes: &[u8]) -> HaRpc {
        if epoch < self.epoch() {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        }
        let Ok(env) = HaWalEnvelope::decode(env_bytes) else {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        };
        if env.epoch < self.epoch() || env.epoch != epoch {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        }
        if env.epoch > self.epoch() || self.role() == HaRole::Leader {
            self.step_down_to(env.epoch, self.leader_addr.clone());
        }
        self.last_contact_ms = now_epoch_ms();
        let last = self.last_log_seq();
        if env.seq <= last {
            let matches = self
                .log
                .iter()
                .find(|e| e.seq == env.seq)
                .is_some_and(|e| e.epoch == env.epoch && e.payload == env.payload);
            if matches {
                self.advance_committed(leader_commit);
            }
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: last,
                success: matches,
            };
        }
        if env.seq != last.saturating_add(1) {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: last,
                success: false,
            };
        }
        if self.cursor.accept(&env).is_err() {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: last,
                success: false,
            };
        }
        self.log.push(InternalEntry {
            epoch: env.epoch,
            term_index: env.term_index,
            seq: env.seq,
            payload: env.payload,
        });
        self.advance_committed(leader_commit);
        HaRpc::AppendAck {
            epoch: self.epoch(),
            follower: self.id.clone(),
            matched_seq: self.last_log_seq(),
            success: true,
        }
    }

    fn handle_leader_beacon(
        &mut self,
        epoch: u64,
        leader_commit: u64,
        leader_id: &str,
        leader_addr: &str,
    ) -> HaRpc {
        let now = Instant::now();
        if epoch < self.epoch() {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        }
        if epoch == self.epoch() && self.role() == HaRole::Leader && leader_id != self.id {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        }
        if epoch > self.epoch() {
            self.term_index = 0;
        }
        let ok = self.election.on_heartbeat(epoch, leader_id, now);
        if ok {
            self.leader_addr = Some(leader_addr.to_owned());
            self.last_contact_ms = now_epoch_ms();
            self.advance_committed(leader_commit);
        }
        HaRpc::AppendAck {
            epoch: self.epoch(),
            follower: self.id.clone(),
            matched_seq: self.last_log_seq(),
            success: ok,
        }
    }

    fn handle_vote_request(&mut self, epoch: u64, candidate: &str, last_seq: u64) -> HaRpc {
        let req = VoteRequest {
            epoch,
            candidate: candidate.to_owned(),
            last_seq,
        };
        let reply = self.election.state.handle_vote(&req, self.last_log_seq());
        if reply.granted {
            self.last_contact_ms = now_epoch_ms();
            if self.election.state.role != HaRole::Leader {
                self.leader_addr = None;
            }
        }
        HaRpc::AppendAck {
            epoch: reply.epoch,
            follower: reply.voter,
            matched_seq: self.last_log_seq(),
            success: reply.granted,
        }
    }

    fn handle_install_snapshot(
        &mut self,
        epoch: u64,
        snapshot_seq: u64,
        offset: u64,
        done: bool,
        data: &[u8],
    ) -> HaRpc {
        if epoch < self.epoch() || data.len() > MAX_SNAPSHOT_CHUNK {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        }
        if epoch > self.epoch() || self.role() == HaRole::Leader {
            self.step_down_to(epoch, self.leader_addr.clone());
        }
        self.last_contact_ms = now_epoch_ms();
        if offset == 0 {
            self.snapshot_buf.clear();
            self.snapshot_expected_offset = 0;
            self.snapshot_seq = snapshot_seq;
        } else if offset != self.snapshot_expected_offset || snapshot_seq != self.snapshot_seq {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        }
        let Some(new_len) = self.snapshot_buf.len().checked_add(data.len()) else {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        };
        if new_len > MAX_HA_RPC_BYTES {
            self.snapshot_buf.clear();
            self.snapshot_expected_offset = 0;
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        }
        self.snapshot_buf.extend_from_slice(data);
        self.snapshot_expected_offset = offset.saturating_add(data.len() as u64);
        if !done {
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: true,
            };
        }
        let Ok(entries) = decode_snapshot(&self.snapshot_buf) else {
            self.snapshot_buf.clear();
            self.snapshot_expected_offset = 0;
            return HaRpc::AppendAck {
                epoch: self.epoch(),
                follower: self.id.clone(),
                matched_seq: self.last_log_seq(),
                success: false,
            };
        };
        self.snapshot_buf.clear();
        self.snapshot_expected_offset = 0;
        if entries.last().map_or(0, |e| e.seq) >= self.last_log_seq() {
            let mut new_cursor = EpochCursor::default();
            for entry in &entries {
                let probe = HaWalEnvelope {
                    epoch: entry.epoch,
                    term_index: entry.term_index,
                    seq: entry.seq,
                    payload: Vec::new(),
                };
                if new_cursor.accept(&probe).is_err() {
                    return HaRpc::AppendAck {
                        epoch: self.epoch(),
                        follower: self.id.clone(),
                        matched_seq: self.last_log_seq(),
                        success: false,
                    };
                }
            }
            self.cursor = new_cursor;
            self.log = entries;
            self.quorum.note_snapshot(snapshot_seq);
            self.advance_committed(snapshot_seq);
        }
        HaRpc::AppendAck {
            epoch: self.epoch(),
            follower: self.id.clone(),
            matched_seq: self.last_log_seq(),
            success: true,
        }
    }

    fn encode_log_snapshot(&self) -> (u64, Vec<u8>) {
        let mut out = Vec::new();
        out.extend_from_slice(&SNAPSHOT_MAGIC);
        let count = u32::try_from(self.log.len().min(MAX_ENTRIES)).unwrap_or(0);
        out.extend_from_slice(&count.to_le_bytes());
        for entry in self.log.iter().take(count as usize) {
            out.extend_from_slice(&entry.epoch.to_le_bytes());
            out.extend_from_slice(&entry.term_index.to_le_bytes());
            out.extend_from_slice(&entry.seq.to_le_bytes());
            let len = u32::try_from(entry.payload.len()).unwrap_or(0);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&entry.payload);
        }
        (self.last_log_seq(), out)
    }

    fn status_response(&self) -> ClientHaResponse {
        ClientHaResponse::StatusOk {
            epoch: self.epoch(),
            role: self.role(),
            applied_seq: self.applied_seq,
            committed_seq: self.committed_seq,
            leader_addr: self.leader_addr.clone(),
        }
    }

    fn role_code(role: HaRole) -> u8 {
        match role {
            HaRole::Standby => ROLE_STANDBY,
            HaRole::Candidate => ROLE_CANDIDATE,
            HaRole::Leader => ROLE_LEADER,
        }
    }
}

/// Optional callback invoked after a replicated WAL entry or snapshot batch is accepted.
///
/// Invoked outside the HA state mutex and before returning `AppendAck` so callers can durably
/// persist replicated store chunks prior to acknowledging quorum replication.
pub type StoreSyncSink = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Checked variant of [`StoreSyncSink`] returning `false` when durable disk persistence failed,
/// causing [`HaReplicaNode`] to roll back the uncommitted entry and return `AppendAck(false)`.
pub(crate) type CheckedStoreSyncSink = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

struct SharedNode {
    id: String,
    listen_addr: String,
    peers: Vec<PeerEndpoint>,
    mac_key: Vec<u8>,
    read_wait: Duration,
    promotion_policy: HaPromotionPolicy,
    wal_sink: Option<CheckedStoreSyncSink>,
    wal_sink_lock: Mutex<()>,
    shutdown: AtomicBool,
    active_conns: AtomicUsize,
    epoch_mirror: AtomicU64,
    role_mirror: AtomicU8,
    applied_mirror: AtomicU64,
    committed_mirror: AtomicU64,
    state: Mutex<HaClusterRuntime>,
    notify: Condvar,
}

impl SharedNode {
    fn sync_mirrors(&self, rt: &HaClusterRuntime) {
        self.epoch_mirror.store(rt.epoch(), Ordering::Release);
        self.role_mirror
            .store(HaClusterRuntime::role_code(rt.role()), Ordering::Release);
        self.applied_mirror
            .store(rt.applied_seq(), Ordering::Release);
        self.committed_mirror
            .store(rt.committed_seq(), Ordering::Release);
    }

    fn lock_state(&self) -> io::Result<MutexGuard<'_, HaClusterRuntime>> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("HA node state mutex poisoned"))
    }

    fn handle_write_commit(&self, payload: Vec<u8>) -> ClientHaResponse {
        let now = Instant::now();
        let (epoch, term_index, seq, leader_commit, env_bytes, peers) = {
            let Ok(mut rt) = self.lock_state() else {
                return ClientHaResponse::Error {
                    code: ERR_MALFORMED,
                    message: "node state lock poisoned".to_owned(),
                };
            };
            match rt.begin_write(payload, now) {
                Ok((epoch, term_index, seq, leader_commit, env_bytes)) => (
                    epoch,
                    term_index,
                    seq,
                    leader_commit,
                    env_bytes,
                    self.peers.clone(),
                ),
                Err(WriteRejected::NotLeader { epoch, leader_addr }) => {
                    return ClientHaResponse::NotLeader { epoch, leader_addr };
                }
                Err(WriteRejected::LeaseExpired { epoch }) => {
                    return ClientHaResponse::Error {
                        code: ERR_LEASE_EXPIRED,
                        message: format!("leader lease expired at epoch {epoch}"),
                    };
                }
                Err(WriteRejected::NoQuorum {
                    epoch,
                    acked,
                    needed,
                }) => {
                    return ClientHaResponse::Error {
                        code: ERR_NO_QUORUM,
                        message: format!("no quorum at epoch {epoch}: {acked}/{needed}"),
                    };
                }
                Err(WriteRejected::TooLarge(n)) => {
                    return ClientHaResponse::Error {
                        code: ERR_TOO_LARGE,
                        message: format!("payload too large ({n} bytes)"),
                    };
                }
            }
        };

        let mut acked_peers = Vec::new();
        let mut higher_epoch = None;
        let append_msg = HaRpc::AppendEntries {
            epoch,
            term_index,
            seq,
            leader_commit,
            payload: env_bytes,
        };
        for peer in &peers {
            if let Ok(HaRpc::AppendAck {
                epoch: peer_epoch,
                follower,
                matched_seq,
                success,
            }) = send_peer_rpc(&peer.addr, &append_msg, &self.mac_key)
            {
                if peer_epoch > epoch {
                    higher_epoch = Some(peer_epoch);
                    break;
                }
                if success && matched_seq >= seq {
                    acked_peers.push(follower);
                } else if matched_seq < seq && self.push_snapshot_to_peer(&peer.addr, epoch) {
                    acked_peers.push(peer.id.clone());
                }
            }
        }

        if let Some(new_epoch) = higher_epoch {
            if let Ok(mut rt) = self.lock_state() {
                rt.step_down_to(new_epoch, None);
                self.sync_mirrors(&rt);
                self.notify.notify_all();
            }
            return ClientHaResponse::NotLeader {
                epoch: new_epoch,
                leader_addr: None,
            };
        }

        let commit_result = {
            let Ok(mut rt) = self.lock_state() else {
                return ClientHaResponse::Error {
                    code: ERR_MALFORMED,
                    message: "node state lock poisoned".to_owned(),
                };
            };
            let res = rt.finish_write(epoch, seq, &acked_peers, Instant::now());
            self.sync_mirrors(&rt);
            self.notify.notify_all();
            res
        };

        match commit_result {
            Ok(()) => {
                // Push immediate commit-watermark advance so causal reads on standbys succeed
                // without waiting for the next heartbeat tick.
                let beacon = encode_leader_beacon(&self.id, &self.listen_addr);
                let commit_hb = HaRpc::AppendEntries {
                    epoch,
                    term_index: 0,
                    seq,
                    leader_commit: seq,
                    payload: beacon,
                };
                for peer in &peers {
                    if acked_peers.iter().any(|id| id == &peer.id)
                        && let Ok(HaRpc::AppendAck { epoch: p_ep, .. }) =
                            send_peer_rpc(&peer.addr, &commit_hb, &self.mac_key)
                        && p_ep > epoch
                        && let Ok(mut rt) = self.lock_state()
                    {
                        rt.step_down_to(p_ep, None);
                        self.sync_mirrors(&rt);
                        self.notify.notify_all();
                    }
                }
                ClientHaResponse::WriteAck { epoch, seq }
            }
            Err(WriteRejected::NotLeader { epoch, leader_addr }) => {
                ClientHaResponse::NotLeader { epoch, leader_addr }
            }
            Err(WriteRejected::NoQuorum {
                epoch,
                acked,
                needed,
            }) => ClientHaResponse::Error {
                code: ERR_NO_QUORUM,
                message: format!("no quorum at epoch {epoch}: {acked}/{needed}"),
            },
            Err(WriteRejected::LeaseExpired { epoch }) => ClientHaResponse::Error {
                code: ERR_LEASE_EXPIRED,
                message: format!("leader lease expired at epoch {epoch}"),
            },
            Err(WriteRejected::TooLarge(n)) => ClientHaResponse::Error {
                code: ERR_TOO_LARGE,
                message: format!("payload too large ({n} bytes)"),
            },
        }
    }

    fn push_snapshot_to_peer(&self, addr: &str, epoch: u64) -> bool {
        let (snap_seq, bytes) = {
            let Ok(rt) = self.lock_state() else {
                return false;
            };
            rt.encode_log_snapshot()
        };
        if bytes.is_empty() {
            return false;
        }
        let mut offset = 0_usize;
        while offset < bytes.len() {
            let end = offset.saturating_add(MAX_SNAPSHOT_CHUNK).min(bytes.len());
            let done = end == bytes.len();
            let msg = HaRpc::InstallSnapshot {
                epoch,
                snapshot_seq: snap_seq,
                offset: offset as u64,
                done,
                data: bytes[offset..end].to_vec(),
            };
            match send_peer_rpc(addr, &msg, &self.mac_key) {
                Ok(HaRpc::AppendAck {
                    epoch: peer_epoch,
                    success: true,
                    ..
                }) if peer_epoch <= epoch => {
                    offset = end;
                    if done {
                        return true;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    fn handle_read_query(&self, min_seq: u64) -> ClientHaResponse {
        let deadline = Instant::now() + self.read_wait;
        let Ok(mut guard) = self.lock_state() else {
            return ClientHaResponse::Error {
                code: ERR_MALFORMED,
                message: "node state lock poisoned".to_owned(),
            };
        };
        loop {
            match guard.query_read(min_seq) {
                Ok((epoch, applied_seq, entries)) => {
                    return ClientHaResponse::ReadOk {
                        epoch,
                        applied_seq,
                        entries,
                    };
                }
                Err(ReplicaError::NotReady | ReplicaError::Stale { .. }) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ClientHaResponse::StaleReplica {
                            min_seq,
                            applied_seq: guard.applied_seq(),
                            leader_addr: guard.leader_addr(),
                        };
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return ClientHaResponse::StaleReplica {
                            min_seq,
                            applied_seq: guard.applied_seq(),
                            leader_addr: guard.leader_addr(),
                        };
                    }
                    guard = match self.notify.wait_timeout(guard, remaining) {
                        Ok((g, _)) => g,
                        Err(poison) => poison.into_inner().0,
                    };
                }
            }
        }
    }

    fn attempt_promote(&self, now_ms: u64, ignore_can_promote: bool) -> ClientHaResponse {
        let (vote_req, quorum_needed, peers) = {
            let Ok(mut rt) = self.lock_state() else {
                return ClientHaResponse::Error {
                    code: ERR_MALFORMED,
                    message: "node state lock poisoned".to_owned(),
                };
            };
            if !ignore_can_promote && self.promotion_policy == HaPromotionPolicy::FollowerOnly {
                return ClientHaResponse::PromotionResult {
                    promoted: false,
                    epoch: rt.epoch(),
                    role: rt.role(),
                    leader_addr: rt.leader_addr(),
                };
            }
            if rt.role() == HaRole::Leader {
                return ClientHaResponse::PromotionResult {
                    promoted: false,
                    epoch: rt.epoch(),
                    role: rt.role(),
                    leader_addr: rt.leader_addr(),
                };
            }
            if now_ms.saturating_sub(rt.last_contact_ms) < rt.lease_ms {
                return ClientHaResponse::PromotionResult {
                    promoted: false,
                    epoch: rt.epoch(),
                    role: rt.role(),
                    leader_addr: rt.leader_addr(),
                };
            }
            let last_seq = rt.last_log_seq();
            let req = rt.election.state.start_election(last_seq);
            rt.term_index = 0;
            self.sync_mirrors(&rt);
            (req, rt.quorum(), self.peers.clone())
        };

        let vote_payload = encode_vote_request(&self.id, &self.listen_addr);
        let vote_rpc = HaRpc::AppendEntries {
            epoch: vote_req.epoch,
            term_index: 0,
            seq: vote_req.last_seq,
            leader_commit: 0,
            payload: vote_payload,
        };

        let mut replies = Vec::new();
        for peer in &peers {
            if let Ok(HaRpc::AppendAck {
                epoch,
                follower,
                matched_seq: _,
                success,
            }) = send_peer_rpc(&peer.addr, &vote_rpc, &self.mac_key)
            {
                replies.push(VoteReply {
                    epoch,
                    granted: success,
                    voter: follower,
                });
            }
        }

        let (promoted, epoch, role, leader_addr, commit_seq, log_seq) = {
            let Ok(mut rt) = self.lock_state() else {
                return ClientHaResponse::Error {
                    code: ERR_MALFORMED,
                    message: "node state lock poisoned".to_owned(),
                };
            };
            let now = Instant::now();
            let mut became_leader = quorum_needed <= 1;
            if became_leader {
                rt.election.state.role = HaRole::Leader;
                rt.election.state.leader = Some(self.id.clone());
                rt.leader_addr = Some(self.listen_addr.clone());
                rt.renew_lease(now, now_epoch_ms());
            } else {
                for reply in &replies {
                    if let Some(HaAction::BecameLeader { .. }) =
                        rt.election.on_vote_reply(reply, now)
                    {
                        became_leader = true;
                        rt.leader_addr = Some(self.listen_addr.clone());
                        rt.last_contact_ms = now_epoch_ms();
                        rt.last_heartbeat_sent_ms = now_epoch_ms();
                        break;
                    }
                }
            }
            if !became_leader && rt.role() == HaRole::Candidate {
                let cur_epoch = rt.epoch();
                let cur_leader = rt.leader_addr.clone();
                rt.election.state.step_down(cur_epoch, cur_leader);
            }
            self.sync_mirrors(&rt);
            self.notify.notify_all();
            (
                became_leader,
                rt.epoch(),
                rt.role(),
                rt.leader_addr(),
                rt.committed_seq(),
                rt.last_log_seq(),
            )
        };

        if promoted {
            let beacon = encode_leader_beacon(&self.id, &self.listen_addr);
            let hb = HaRpc::AppendEntries {
                epoch,
                term_index: 0,
                seq: log_seq,
                leader_commit: commit_seq,
                payload: beacon,
            };
            for peer in &peers {
                if let Ok(HaRpc::AppendAck { epoch: p_ep, .. }) =
                    send_peer_rpc(&peer.addr, &hb, &self.mac_key)
                    && p_ep > epoch
                    && let Ok(mut rt) = self.lock_state()
                {
                    rt.step_down_to(p_ep, None);
                    self.sync_mirrors(&rt);
                    self.notify.notify_all();
                }
            }
        }

        ClientHaResponse::PromotionResult {
            promoted,
            epoch,
            role,
            leader_addr,
        }
    }

    fn handle_peer_rpc(&self, rpc: HaRpc) -> HaRpc {
        let needs_sink_guard = self.wal_sink.is_some()
            && match &rpc {
                HaRpc::AppendEntries { payload, .. } => payload.starts_with(&HA_WAL_MAGIC),
                HaRpc::InstallSnapshot { done, .. } => *done,
                HaRpc::AppendAck { .. } => false,
            };
        let _sink_guard = needs_sink_guard.then(|| {
            self.wal_sink_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let mut sync_payloads = Vec::new();
        let (mut out, rollback) = {
            let Ok(mut rt) = self.lock_state() else {
                return HaRpc::AppendAck {
                    epoch: self.epoch_mirror.load(Ordering::Acquire),
                    follower: self.id.clone(),
                    matched_seq: 0,
                    success: false,
                };
            };
            let prev_last = rt.last_log_seq();
            let saved = (rt.cursor, rt.log.len(), rt.applied_seq, rt.committed_seq);
            let reply = match rpc {
                HaRpc::AppendEntries {
                    epoch,
                    term_index: _,
                    seq,
                    leader_commit,
                    payload,
                } => {
                    if payload.is_empty() {
                        if epoch < rt.epoch() {
                            HaRpc::AppendAck {
                                epoch: rt.epoch(),
                                follower: self.id.clone(),
                                matched_seq: rt.last_log_seq(),
                                success: false,
                            }
                        } else {
                            if epoch > rt.epoch() {
                                rt.step_down_to(epoch, None);
                            }
                            rt.last_contact_ms = now_epoch_ms();
                            rt.advance_committed(leader_commit);
                            HaRpc::AppendAck {
                                epoch: rt.epoch(),
                                follower: self.id.clone(),
                                matched_seq: rt.last_log_seq(),
                                success: true,
                            }
                        }
                    } else if payload.starts_with(&HA_WAL_MAGIC) {
                        let ack = rt.handle_append_wal(epoch, leader_commit, &payload);
                        if self.wal_sink.is_some()
                            && rt.last_log_seq() > prev_last
                            && let Ok(env) = HaWalEnvelope::decode(&payload)
                        {
                            sync_payloads.push(env.payload);
                        }
                        ack
                    } else if let Some((leader_id, leader_addr)) = decode_leader_beacon(&payload) {
                        rt.handle_leader_beacon(epoch, leader_commit, &leader_id, &leader_addr)
                    } else if let Some((cand_id, _cand_addr)) = decode_vote_request(&payload) {
                        rt.handle_vote_request(epoch, &cand_id, seq)
                    } else {
                        HaRpc::AppendAck {
                            epoch: rt.epoch(),
                            follower: self.id.clone(),
                            matched_seq: rt.last_log_seq(),
                            success: false,
                        }
                    }
                }
                HaRpc::InstallSnapshot {
                    epoch,
                    snapshot_seq,
                    offset,
                    done,
                    data,
                } => {
                    let ack = rt.handle_install_snapshot(epoch, snapshot_seq, offset, done, &data);
                    if done && self.wal_sink.is_some() && rt.last_log_seq() > prev_last {
                        for entry in &rt.log {
                            if entry.seq > prev_last {
                                sync_payloads.push(entry.payload.clone());
                            }
                        }
                    }
                    ack
                }
                HaRpc::AppendAck { epoch, .. } => HaRpc::AppendAck {
                    epoch: rt.epoch().max(epoch),
                    follower: self.id.clone(),
                    matched_seq: rt.last_log_seq(),
                    success: true,
                },
            };
            self.sync_mirrors(&rt);
            self.notify.notify_all();
            (reply, (!sync_payloads.is_empty()).then_some(saved))
        };
        if let Some(sink) = &self.wal_sink
            && !sync_payloads.is_empty()
        {
            let all_ok = sync_payloads.iter().all(|payload| sink(payload));
            if !all_ok
                && let Some((prev_cursor, prev_len, prev_applied, prev_committed)) = rollback
                && let Ok(mut rt) = self.lock_state()
            {
                rt.cursor = prev_cursor;
                rt.log.truncate(prev_len);
                rt.applied_seq = prev_applied;
                rt.committed_seq = prev_committed;
                self.sync_mirrors(&rt);
                out = HaRpc::AppendAck {
                    epoch: rt.epoch(),
                    follower: self.id.clone(),
                    matched_seq: rt.last_log_seq(),
                    success: false,
                };
            }
        }
        out
    }

    fn watchdog_step(&self) {
        enum Action {
            None,
            Heartbeat {
                epoch: u64,
                seq: u64,
                leader_commit: u64,
                quorum: usize,
                peers: Vec<PeerEndpoint>,
            },
            Promote,
        }
        let now = Instant::now();
        let now_ms = now_epoch_ms();
        let action = {
            let Ok(mut rt) = self.lock_state() else {
                return;
            };
            match rt.role() {
                HaRole::Leader => {
                    if !rt.election.state.holds_lease(now) && rt.quorum() > 1 {
                        let epoch = rt.epoch();
                        rt.step_down_to(epoch, None);
                        self.sync_mirrors(&rt);
                        self.notify.notify_all();
                        Action::None
                    } else if now_ms.saturating_sub(rt.last_heartbeat_sent_ms) >= rt.heartbeat_ms {
                        rt.last_heartbeat_sent_ms = now_ms;
                        Action::Heartbeat {
                            epoch: rt.epoch(),
                            seq: rt.last_log_seq(),
                            leader_commit: rt.committed_seq(),
                            quorum: rt.quorum(),
                            peers: self.peers.clone(),
                        }
                    } else {
                        Action::None
                    }
                }
                HaRole::Standby | HaRole::Candidate => {
                    if self.promotion_policy == HaPromotionPolicy::Automatic
                        && now_ms.saturating_sub(rt.last_contact_ms) >= rt.lease_ms
                    {
                        Action::Promote
                    } else {
                        Action::None
                    }
                }
            }
        };

        match action {
            Action::None => {}
            Action::Promote => {
                let _outcome = self.attempt_promote(now_ms, false);
            }
            Action::Heartbeat {
                epoch,
                seq,
                leader_commit,
                quorum,
                peers,
            } => {
                let beacon = encode_leader_beacon(&self.id, &self.listen_addr);
                let msg = HaRpc::AppendEntries {
                    epoch,
                    term_index: 0,
                    seq,
                    leader_commit,
                    payload: beacon,
                };
                let mut acks = 1_usize;
                let mut higher_epoch = None;
                let mut lagging = Vec::new();
                for peer in &peers {
                    if let Ok(HaRpc::AppendAck {
                        epoch: peer_epoch,
                        matched_seq,
                        ..
                    }) = send_peer_rpc(&peer.addr, &msg, &self.mac_key)
                    {
                        if peer_epoch > epoch {
                            higher_epoch = Some(peer_epoch);
                            break;
                        }
                        acks += 1;
                        if matched_seq < seq {
                            lagging.push(peer.addr.clone());
                        }
                    }
                }
                if let Some(new_epoch) = higher_epoch {
                    if let Ok(mut rt) = self.lock_state() {
                        rt.step_down_to(new_epoch, None);
                        self.sync_mirrors(&rt);
                        self.notify.notify_all();
                    }
                    return;
                }
                if acks >= quorum
                    && let Ok(mut rt) = self.lock_state()
                    && rt.epoch() == epoch
                    && rt.role() == HaRole::Leader
                {
                    rt.renew_lease(Instant::now(), now_epoch_ms());
                }
                for peer_addr in lagging {
                    let _ok = self.push_snapshot_to_peer(&peer_addr, epoch);
                }
            }
        }
    }
}

/// Builder for a live TCP HA replica node.
pub struct HaReplicaNode;

impl HaReplicaNode {
    /// Bind `config.bind_addr` and spawn the HA accept and watchdog threads.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if binding the TCP listener or reading its local address fails.
    pub fn start(config: HaNodeConfig) -> io::Result<HaSocketHandle> {
        let listener = TcpListener::bind(&config.bind_addr)?;
        Self::start_with_listener(config, listener)
    }

    /// Start the HA accept and watchdog threads using an already-bound `listener`.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if querying the listener's local address or spawning background
    /// threads fails.
    pub fn start_with_listener(
        config: HaNodeConfig,
        listener: TcpListener,
    ) -> io::Result<HaSocketHandle> {
        Self::start_with_listener_and_sink(config, listener, None)
    }

    /// Start the HA accept and watchdog threads with an already-bound `listener` and optional
    /// [`StoreSyncSink`] callback for applying accepted WAL replication payloads.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if querying the listener's local address or spawning background
    /// threads fails.
    pub fn start_with_listener_and_sink(
        config: HaNodeConfig,
        listener: TcpListener,
        wal_sink: Option<StoreSyncSink>,
    ) -> io::Result<HaSocketHandle> {
        let checked = wal_sink.map(|sink| -> CheckedStoreSyncSink {
            Arc::new(move |payload: &[u8]| {
                sink(payload);
                true
            })
        });
        Self::start_with_listener_and_checked_sink(config, listener, checked)
    }

    pub(crate) fn start_with_listener_and_checked_sink(
        config: HaNodeConfig,
        listener: TcpListener,
        wal_sink: Option<CheckedStoreSyncSink>,
    ) -> io::Result<HaSocketHandle> {
        let socket_addr = listener.local_addr()?;
        let listen_addr = socket_addr.to_string();
        let tick_ms = (config.heartbeat_ms / 2).clamp(10, 50);
        let runtime = HaClusterRuntime::new(&config, listen_addr.clone());
        let initial_epoch = runtime.epoch();
        let initial_role = HaClusterRuntime::role_code(runtime.role());
        let initial_leader = config.initial_leader;
        let peers = config.peers.clone();
        let mac_key = config.mac_key.clone();
        let id = config.id.clone();

        let shared = Arc::new(SharedNode {
            id: config.id,
            listen_addr: listen_addr.clone(),
            peers: config.peers,
            mac_key: config.mac_key,
            read_wait: Duration::from_millis(config.read_wait_ms),
            promotion_policy: config.promotion_policy,
            wal_sink,
            wal_sink_lock: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            active_conns: AtomicUsize::new(0),
            epoch_mirror: AtomicU64::new(initial_epoch),
            role_mirror: AtomicU8::new(initial_role),
            applied_mirror: AtomicU64::new(0),
            committed_mirror: AtomicU64::new(0),
            state: Mutex::new(runtime),
            notify: Condvar::new(),
        });

        let accept_shared = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name(format!("purr-ha-accept-{}", shared.id))
            .spawn(move || accept_loop(listener, accept_shared))?;

        let watch_shared = Arc::clone(&shared);
        let watch_thread = thread::Builder::new()
            .name(format!("purr-ha-watch-{}", shared.id))
            .spawn(move || {
                // spin-bounded: condvar wait_timeout sleeps `tick_ms` per iteration until shutdown.
                loop {
                    if watch_shared.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    watch_shared.watchdog_step();
                    if let Ok(guard) = watch_shared.lock_state() {
                        if watch_shared
                            .notify
                            .wait_timeout(guard, Duration::from_millis(tick_ms))
                            .is_err()
                        {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            })?;

        // Send initial leader beacon immediately so standbys learn the Primary address right away.
        if initial_leader {
            let beacon = encode_leader_beacon(&id, &listen_addr);
            let hb = HaRpc::AppendEntries {
                epoch: initial_epoch,
                term_index: 0,
                seq: 0,
                leader_commit: 0,
                payload: beacon,
            };
            for peer in &peers {
                if let Ok(HaRpc::AppendAck { epoch: p_ep, .. }) =
                    send_peer_rpc(&peer.addr, &hb, &mac_key)
                    && p_ep > initial_epoch
                    && let Ok(mut rt) = shared.lock_state()
                {
                    rt.step_down_to(p_ep, None);
                    shared.sync_mirrors(&rt);
                    shared.notify.notify_all();
                }
            }
        }

        Ok(HaSocketHandle {
            socket_addr,
            shared,
            threads: Mutex::new(vec![accept_thread, watch_thread]),
        })
    }
}

/// Handle to a running [`HaReplicaNode`]; stops cleanly on [`Self::stop`] or drop.
pub struct HaSocketHandle {
    socket_addr: SocketAddr,
    shared: Arc<SharedNode>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl HaSocketHandle {
    /// Bound TCP address string (`ip:port`).
    #[must_use]
    pub fn listen_addr(&self) -> &str {
        &self.shared.listen_addr
    }

    /// Bound [`SocketAddr`].
    #[must_use]
    pub const fn socket_addr(&self) -> SocketAddr {
        self.socket_addr
    }

    /// Node identifier.
    #[must_use]
    pub fn node_id(&self) -> &str {
        &self.shared.id
    }

    /// Current HA role observed by this node.
    #[must_use]
    pub fn role(&self) -> HaRole {
        match self.shared.role_mirror.load(Ordering::Acquire) {
            ROLE_LEADER => HaRole::Leader,
            ROLE_CANDIDATE => HaRole::Candidate,
            _ => HaRole::Standby,
        }
    }

    /// Current election epoch.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.shared.epoch_mirror.load(Ordering::Acquire)
    }

    /// Highest sequence published to the local [`ReadReplica`].
    #[must_use]
    pub fn applied_seq(&self) -> u64 {
        self.shared.applied_mirror.load(Ordering::Acquire)
    }

    /// Highest sequence known committed.
    #[must_use]
    pub fn committed_seq(&self) -> u64 {
        self.shared.committed_mirror.load(Ordering::Acquire)
    }

    /// Known Primary socket address, if learned.
    #[must_use]
    pub fn leader_addr(&self) -> Option<String> {
        self.shared
            .lock_state()
            .ok()
            .and_then(|rt| rt.leader_addr())
    }

    /// Submit a local replicated write directly through this node's quorum commit pipeline.
    #[must_use]
    pub fn commit_internal(&self, payload: Vec<u8>) -> ClientHaResponse {
        self.shared.handle_write_commit(payload)
    }

    /// Attempt lease-expiry promotion locally at `now_ms`.
    #[must_use]
    pub fn trigger_promote(&self, now_ms: u64) -> ClientHaResponse {
        self.shared.attempt_promote(now_ms, true)
    }

    /// Shut down the listener and join background threads (idempotent).
    pub fn stop(&self) {
        let already = self.shared.shutdown.swap(true, Ordering::AcqRel);
        self.shared.notify.notify_all();
        if !already
            && let Ok(stream) =
                TcpStream::connect_timeout(&self.socket_addr, Duration::from_millis(100))
        {
            drop(stream);
        }
        let handles = match self.threads.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(poison) => std::mem::take(&mut *poison.into_inner()),
        };
        for handle in handles {
            if handle.join().is_err() {
                // Worker exited abnormally; continue joining remaining threads.
            }
        }
    }
}

impl Drop for HaSocketHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<SharedNode>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    for incoming in listener.incoming() {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else {
            continue;
        };
        // Reap finished worker threads to keep the handle vec bounded.
        workers.retain(|h| !h.is_finished());
        if shared.active_conns.load(Ordering::Acquire) >= MAX_ACTIVE_CONNS {
            drop(stream);
            continue;
        }
        shared.active_conns.fetch_add(1, Ordering::AcqRel);
        let conn_shared = Arc::clone(&shared);
        if let Ok(handle) = thread::Builder::new()
            .name(format!("purr-ha-conn-{}", shared.id))
            .spawn(move || {
                handle_connection(stream, &conn_shared);
                conn_shared.active_conns.fetch_sub(1, Ordering::AcqRel);
            })
        {
            workers.push(handle);
        } else {
            shared.active_conns.fetch_sub(1, Ordering::AcqRel);
        }
    }
    for handle in workers {
        if handle.join().is_err() {
            // Continue draining remaining connections on shutdown.
        }
    }
}

fn handle_connection(mut stream: TcpStream, shared: &SharedNode) {
    if stream.set_nodelay(true).is_err()
        || stream.set_read_timeout(Some(SERVER_READ_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(PEER_IO_TIMEOUT)).is_err()
    {
        return;
    }
    let mut mac_buf = Vec::new();
    let mut client_buf = Vec::new();
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut magic = [0_u8; 4];
        match read_exact_or_idle(&mut stream, &mut magic, &shared.shutdown) {
            Ok(true) => {}
            Ok(false) | Err(_) => return,
        }
        if magic == HA_RPC_MAGIC {
            let mut len_bytes = [0_u8; 4];
            if !matches!(
                read_exact_or_idle(&mut stream, &mut len_bytes, &shared.shutdown),
                Ok(true)
            ) {
                return;
            }
            let body_len = u32::from_le_bytes(len_bytes) as usize;
            if body_len > MAX_HA_RPC_BYTES {
                let err_resp = ClientHaResponse::Error {
                    code: ERR_TOO_LARGE,
                    message: format!("HA RPC frame too large ({body_len} bytes)"),
                };
                if encode_client_response(&err_resp, &mut client_buf).is_ok()
                    && stream.write_all(&client_buf).is_err()
                {
                    return;
                }
                return;
            }
            let Some(total_len) = HA_RPC_HEADER.checked_add(body_len) else {
                return;
            };
            mac_buf.clear();
            mac_buf.reserve(total_len.min(HA_RPC_HEADER + MAX_PREALLOC_BYTES));
            mac_buf.extend_from_slice(&magic);
            mac_buf.extend_from_slice(&len_bytes);
            mac_buf.resize(total_len, 0);
            if !matches!(
                read_exact_or_idle(&mut stream, &mut mac_buf[8..], &shared.shutdown),
                Ok(true)
            ) {
                return;
            }
            let rpc = match decode_frame(&mac_buf, &shared.mac_key) {
                Ok(msg) => msg,
                Err(err) => {
                    let err_resp = ClientHaResponse::Error {
                        code: ERR_UNAUTHORIZED,
                        message: err.to_string(),
                    };
                    if encode_client_response(&err_resp, &mut client_buf).is_ok()
                        && stream
                            .write_all(&client_buf)
                            .and_then(|()| stream.flush())
                            .is_err()
                    {
                        return;
                    }
                    return;
                }
            };
            let reply = shared.handle_peer_rpc(rpc);
            if encode_frame(&reply, &shared.mac_key, &mut mac_buf).is_err()
                || stream.write_all(&mac_buf).is_err()
                || stream.flush().is_err()
            {
                return;
            }
        } else if magic == HA_CLIENT_MAGIC {
            let mut len_bytes = [0_u8; 4];
            if !matches!(
                read_exact_or_idle(&mut stream, &mut len_bytes, &shared.shutdown),
                Ok(true)
            ) {
                return;
            }
            let body_len = u32::from_le_bytes(len_bytes) as usize;
            if body_len > MAX_HA_CLIENT_BYTES {
                let err_resp = ClientHaResponse::Error {
                    code: ERR_TOO_LARGE,
                    message: format!("client frame too large ({body_len} bytes)"),
                };
                if encode_client_response(&err_resp, &mut client_buf).is_ok()
                    && stream
                        .write_all(&client_buf)
                        .and_then(|()| stream.flush())
                        .is_err()
                {
                    return;
                }
                return;
            }
            client_buf.clear();
            client_buf.reserve(body_len.min(MAX_PREALLOC_BYTES));
            client_buf.resize(body_len, 0);
            if !matches!(
                read_exact_or_idle(&mut stream, &mut client_buf, &shared.shutdown),
                Ok(true)
            ) {
                return;
            }
            let resp = match decode_client_request_body(&client_buf) {
                Ok(ClientHaRequest::WriteCommit { payload }) => shared.handle_write_commit(payload),
                Ok(ClientHaRequest::ReadQuery { min_seq }) => shared.handle_read_query(min_seq),
                Ok(ClientHaRequest::PromoteIfLeaseExpired { now_ms }) => {
                    shared.attempt_promote(now_ms, true)
                }
                Ok(ClientHaRequest::Status) => match shared.lock_state() {
                    Ok(rt) => rt.status_response(),
                    Err(_) => ClientHaResponse::Error {
                        code: ERR_MALFORMED,
                        message: "node state lock poisoned".to_owned(),
                    },
                },
                Err(err) => ClientHaResponse::Error {
                    code: ERR_MALFORMED,
                    message: err.to_string(),
                },
            };
            if encode_client_response(&resp, &mut client_buf).is_err()
                || stream.write_all(&client_buf).is_err()
                || stream.flush().is_err()
            {
                return;
            }
        } else {
            return;
        }
    }
}

fn read_exact_or_idle(
    stream: &mut TcpStream,
    buf: &mut [u8],
    shutdown: &AtomicBool,
) -> io::Result<bool> {
    let mut read = 0_usize;
    let mut idle_ticks = 0_u32;
    while read < buf.len() {
        match stream.read(&mut buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(false);
                }
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            Ok(n) => {
                read += n;
                idle_ticks = 0;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if shutdown.load(Ordering::Acquire) {
                    return Ok(false);
                }
                if read > 0 {
                    idle_ticks += 1;
                    if idle_ticks > MAX_MID_FRAME_IDLE_TICKS {
                        return Err(io::Error::from(io::ErrorKind::TimedOut));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn send_peer_rpc(addr: &str, msg: &HaRpc, mac_key: &[u8]) -> io::Result<HaRpc> {
    let sock_addr: SocketAddr = addr
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut stream = TcpStream::connect_timeout(&sock_addr, PEER_CONNECT_TIMEOUT)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(PEER_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(PEER_IO_TIMEOUT))?;
    let mut buf = Vec::new();
    encode_frame(msg, mac_key, &mut buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    stream.write_all(&buf)?;
    stream.flush()?;

    let mut head = [0_u8; 8];
    stream.read_exact(&mut head)?;
    if head[..4] != HA_RPC_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected non-PHAR peer reply",
        ));
    }
    let len_bytes: [u8; 4] = head[4..8]
        .try_into()
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let body_len = u32::from_le_bytes(len_bytes) as usize;
    if body_len > MAX_HA_RPC_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "peer HA RPC reply too large",
        ));
    }
    let total = HA_RPC_HEADER
        .checked_add(body_len)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    buf.clear();
    buf.reserve(total.min(HA_RPC_HEADER + MAX_PREALLOC_BYTES));
    buf.extend_from_slice(&head);
    buf.resize(total, 0);
    stream.read_exact(&mut buf[8..])?;
    decode_frame(&buf, mac_key).map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e))
}

fn encode_leader_beacon(leader_id: &str, leader_addr: &str) -> Vec<u8> {
    encode_control_pair(LEADER_BEACON_MAGIC, leader_id, leader_addr)
}

fn decode_leader_beacon(bytes: &[u8]) -> Option<(String, String)> {
    decode_control_pair(LEADER_BEACON_MAGIC, bytes)
}

fn encode_vote_request(candidate_id: &str, candidate_addr: &str) -> Vec<u8> {
    encode_control_pair(VOTE_REQUEST_MAGIC, candidate_id, candidate_addr)
}

fn decode_vote_request(bytes: &[u8]) -> Option<(String, String)> {
    decode_control_pair(VOTE_REQUEST_MAGIC, bytes)
}

fn encode_control_pair(magic: [u8; 4], first: &str, second: &str) -> Vec<u8> {
    let a = first.as_bytes();
    let b = second.as_bytes();
    let cap = 12 + a.len().min(MAX_ADDR_BYTES) + b.len().min(MAX_ADDR_BYTES);
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(&magic);
    let a_len = u32::try_from(a.len()).unwrap_or(0);
    let b_len = u32::try_from(b.len()).unwrap_or(0);
    out.extend_from_slice(&a_len.to_le_bytes());
    out.extend_from_slice(a);
    out.extend_from_slice(&b_len.to_le_bytes());
    out.extend_from_slice(b);
    out
}

fn decode_control_pair(magic: [u8; 4], bytes: &[u8]) -> Option<(String, String)> {
    if bytes.len() < 8 || bytes[..4] != magic {
        return None;
    }
    let mut cursor = &bytes[4..];
    let first = read_string(&mut cursor, MAX_ADDR_BYTES).ok()?;
    let second = read_string(&mut cursor, MAX_ADDR_BYTES).ok()?;
    if !cursor.is_empty() {
        return None;
    }
    Some((first, second))
}

fn decode_snapshot(bytes: &[u8]) -> Result<Vec<InternalEntry>, HaWireError> {
    if bytes.len() < 8 {
        return Err(HaWireError::Truncated);
    }
    if bytes[..4] != SNAPSHOT_MAGIC {
        return Err(HaWireError::BadMagic);
    }
    let mut cursor = &bytes[4..];
    let count = read_u32(&mut cursor)? as usize;
    if count > MAX_ENTRIES {
        return Err(HaWireError::TooLarge(count));
    }
    let mut entries = Vec::with_capacity(count.min(MAX_ENTRIES));
    for _ in 0..count {
        let epoch = read_u64(&mut cursor)?;
        let term_index = read_u64(&mut cursor)?;
        let seq = read_u64(&mut cursor)?;
        let payload = read_bytes(&mut cursor, MAX_HA_CLIENT_BYTES)?;
        entries.push(InternalEntry {
            epoch,
            term_index,
            seq,
            payload,
        });
    }
    if !cursor.is_empty() {
        return Err(HaWireError::Malformed);
    }
    Ok(entries)
}

/// Encode a [`ClientHaRequest`] into a framed `PHAC` byte buffer.
///
/// # Errors
///
/// Returns [`HaWireError::TooLarge`] if the payload or serialized frame exceeds
/// [`MAX_HA_CLIENT_BYTES`].
pub fn encode_client_request(req: &ClientHaRequest, out: &mut Vec<u8>) -> Result<(), HaWireError> {
    let mut body = Vec::new();
    match req {
        ClientHaRequest::WriteCommit { payload } => {
            if payload.len() > MAX_HA_CLIENT_BYTES {
                return Err(HaWireError::TooLarge(payload.len()));
            }
            body.push(1);
            write_bytes(&mut body, payload)?;
        }
        ClientHaRequest::ReadQuery { min_seq } => {
            body.push(2);
            body.extend_from_slice(&min_seq.to_le_bytes());
        }
        ClientHaRequest::PromoteIfLeaseExpired { now_ms } => {
            body.push(3);
            body.extend_from_slice(&now_ms.to_le_bytes());
        }
        ClientHaRequest::Status => {
            body.push(4);
        }
    }
    wrap_client_frame(&body, out)
}

/// Decode a framed `PHAC` [`ClientHaRequest`].
///
/// # Errors
///
/// Returns [`HaWireError`] if magic, length bounds, or payload encoding are invalid.
pub fn decode_client_request(frame: &[u8]) -> Result<ClientHaRequest, HaWireError> {
    let body = unwrap_client_frame(frame)?;
    decode_client_request_body(body)
}

fn decode_client_request_body(body: &[u8]) -> Result<ClientHaRequest, HaWireError> {
    let Some((&tag, mut cursor)) = body.split_first() else {
        return Err(HaWireError::Truncated);
    };
    let req = match tag {
        1 => ClientHaRequest::WriteCommit {
            payload: read_bytes(&mut cursor, MAX_HA_CLIENT_BYTES)?,
        },
        2 => ClientHaRequest::ReadQuery {
            min_seq: read_u64(&mut cursor)?,
        },
        3 => ClientHaRequest::PromoteIfLeaseExpired {
            now_ms: read_u64(&mut cursor)?,
        },
        4 => ClientHaRequest::Status,
        _ => return Err(HaWireError::Malformed),
    };
    if !cursor.is_empty() {
        return Err(HaWireError::Malformed);
    }
    Ok(req)
}

/// Encode a [`ClientHaResponse`] into a framed `PHAC` byte buffer.
///
/// # Errors
///
/// Returns [`HaWireError::TooLarge`] if the serialized frame exceeds [`MAX_HA_CLIENT_BYTES`].
pub fn encode_client_response(
    resp: &ClientHaResponse,
    out: &mut Vec<u8>,
) -> Result<(), HaWireError> {
    let mut body = Vec::new();
    match resp {
        ClientHaResponse::WriteAck { epoch, seq } => {
            body.push(1);
            body.extend_from_slice(&epoch.to_le_bytes());
            body.extend_from_slice(&seq.to_le_bytes());
        }
        ClientHaResponse::NotLeader { epoch, leader_addr } => {
            body.push(2);
            body.extend_from_slice(&epoch.to_le_bytes());
            write_opt_string(&mut body, leader_addr.as_deref(), MAX_ADDR_BYTES)?;
        }
        ClientHaResponse::ReadOk {
            epoch,
            applied_seq,
            entries,
        } => {
            if entries.len() > MAX_ENTRIES {
                return Err(HaWireError::TooLarge(entries.len()));
            }
            body.push(3);
            body.extend_from_slice(&epoch.to_le_bytes());
            body.extend_from_slice(&applied_seq.to_le_bytes());
            let count =
                u32::try_from(entries.len()).map_err(|_| HaWireError::TooLarge(entries.len()))?;
            body.extend_from_slice(&count.to_le_bytes());
            for entry in entries {
                body.extend_from_slice(&entry.epoch.to_le_bytes());
                body.extend_from_slice(&entry.seq.to_le_bytes());
                write_bytes(&mut body, &entry.payload)?;
            }
        }
        ClientHaResponse::StaleReplica {
            min_seq,
            applied_seq,
            leader_addr,
        } => {
            body.push(4);
            body.extend_from_slice(&min_seq.to_le_bytes());
            body.extend_from_slice(&applied_seq.to_le_bytes());
            write_opt_string(&mut body, leader_addr.as_deref(), MAX_ADDR_BYTES)?;
        }
        ClientHaResponse::PromotionResult {
            promoted,
            epoch,
            role,
            leader_addr,
        } => {
            body.push(5);
            body.push(u8::from(*promoted));
            body.extend_from_slice(&epoch.to_le_bytes());
            body.push(HaClusterRuntime::role_code(*role));
            write_opt_string(&mut body, leader_addr.as_deref(), MAX_ADDR_BYTES)?;
        }
        ClientHaResponse::StatusOk {
            epoch,
            role,
            applied_seq,
            committed_seq,
            leader_addr,
        } => {
            body.push(6);
            body.extend_from_slice(&epoch.to_le_bytes());
            body.push(HaClusterRuntime::role_code(*role));
            body.extend_from_slice(&applied_seq.to_le_bytes());
            body.extend_from_slice(&committed_seq.to_le_bytes());
            write_opt_string(&mut body, leader_addr.as_deref(), MAX_ADDR_BYTES)?;
        }
        ClientHaResponse::Error { code, message } => {
            body.push(7);
            body.push(*code);
            write_string(&mut body, message, MAX_ERROR_BYTES)?;
        }
    }
    wrap_client_frame(&body, out)
}

/// Decode a framed `PHAC` [`ClientHaResponse`].
///
/// # Errors
///
/// Returns [`HaWireError`] if magic, length bounds, or payload encoding are invalid.
pub fn decode_client_response(frame: &[u8]) -> Result<ClientHaResponse, HaWireError> {
    let body = unwrap_client_frame(frame)?;
    let Some((&tag, mut cursor)) = body.split_first() else {
        return Err(HaWireError::Truncated);
    };
    let resp = match tag {
        1 => ClientHaResponse::WriteAck {
            epoch: read_u64(&mut cursor)?,
            seq: read_u64(&mut cursor)?,
        },
        2 => ClientHaResponse::NotLeader {
            epoch: read_u64(&mut cursor)?,
            leader_addr: read_opt_string(&mut cursor, MAX_ADDR_BYTES)?,
        },
        3 => {
            let epoch = read_u64(&mut cursor)?;
            let applied_seq = read_u64(&mut cursor)?;
            let count = read_u32(&mut cursor)? as usize;
            if count > MAX_ENTRIES {
                return Err(HaWireError::TooLarge(count));
            }
            let mut entries = Vec::with_capacity(count.min(MAX_ENTRIES));
            for _ in 0..count {
                entries.push(CommittedEntry {
                    epoch: read_u64(&mut cursor)?,
                    seq: read_u64(&mut cursor)?,
                    payload: read_bytes(&mut cursor, MAX_HA_CLIENT_BYTES)?,
                });
            }
            ClientHaResponse::ReadOk {
                epoch,
                applied_seq,
                entries,
            }
        }
        4 => ClientHaResponse::StaleReplica {
            min_seq: read_u64(&mut cursor)?,
            applied_seq: read_u64(&mut cursor)?,
            leader_addr: read_opt_string(&mut cursor, MAX_ADDR_BYTES)?,
        },
        5 => {
            let promoted = read_u8(&mut cursor)? != 0;
            let epoch = read_u64(&mut cursor)?;
            let role = decode_role(read_u8(&mut cursor)?)?;
            let leader_addr = read_opt_string(&mut cursor, MAX_ADDR_BYTES)?;
            ClientHaResponse::PromotionResult {
                promoted,
                epoch,
                role,
                leader_addr,
            }
        }
        6 => {
            let epoch = read_u64(&mut cursor)?;
            let role = decode_role(read_u8(&mut cursor)?)?;
            let applied_seq = read_u64(&mut cursor)?;
            let committed_seq = read_u64(&mut cursor)?;
            let leader_addr = read_opt_string(&mut cursor, MAX_ADDR_BYTES)?;
            ClientHaResponse::StatusOk {
                epoch,
                role,
                applied_seq,
                committed_seq,
                leader_addr,
            }
        }
        7 => ClientHaResponse::Error {
            code: read_u8(&mut cursor)?,
            message: read_string(&mut cursor, MAX_ERROR_BYTES)?,
        },
        _ => return Err(HaWireError::Malformed),
    };
    if !cursor.is_empty() {
        return Err(HaWireError::Malformed);
    }
    Ok(resp)
}

fn decode_role(code: u8) -> Result<HaRole, HaWireError> {
    match code {
        ROLE_STANDBY => Ok(HaRole::Standby),
        ROLE_CANDIDATE => Ok(HaRole::Candidate),
        ROLE_LEADER => Ok(HaRole::Leader),
        _ => Err(HaWireError::Malformed),
    }
}

fn wrap_client_frame(body: &[u8], out: &mut Vec<u8>) -> Result<(), HaWireError> {
    if body.len() > MAX_HA_CLIENT_BYTES {
        return Err(HaWireError::TooLarge(body.len()));
    }
    let len = u32::try_from(body.len()).map_err(|_| HaWireError::TooLarge(body.len()))?;
    out.clear();
    out.reserve(HA_CLIENT_HEADER + body.len().min(MAX_PREALLOC_BYTES));
    out.extend_from_slice(&HA_CLIENT_MAGIC);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    Ok(())
}

fn unwrap_client_frame(frame: &[u8]) -> Result<&[u8], HaWireError> {
    if frame.len() < HA_CLIENT_HEADER {
        return Err(HaWireError::Truncated);
    }
    if frame[..4] != HA_CLIENT_MAGIC {
        return Err(HaWireError::BadMagic);
    }
    let len_bytes: [u8; 4] = frame[4..8].try_into().map_err(|_| HaWireError::Truncated)?;
    let body_len = u32::from_le_bytes(len_bytes) as usize;
    if body_len > MAX_HA_CLIENT_BYTES {
        return Err(HaWireError::TooLarge(body_len));
    }
    let end = HA_CLIENT_HEADER
        .checked_add(body_len)
        .ok_or(HaWireError::TooLarge(body_len))?;
    if frame.len() != end {
        return Err(HaWireError::Truncated);
    }
    Ok(&frame[HA_CLIENT_HEADER..end])
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), HaWireError> {
    if bytes.len() > MAX_HA_CLIENT_BYTES {
        return Err(HaWireError::TooLarge(bytes.len()));
    }
    let len = u32::try_from(bytes.len()).map_err(|_| HaWireError::TooLarge(bytes.len()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn write_string(out: &mut Vec<u8>, text: &str, max_len: usize) -> Result<(), HaWireError> {
    if text.len() > max_len {
        return Err(HaWireError::TooLarge(text.len()));
    }
    let len = u32::try_from(text.len()).map_err(|_| HaWireError::TooLarge(text.len()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

fn write_opt_string(
    out: &mut Vec<u8>,
    text: Option<&str>,
    max_len: usize,
) -> Result<(), HaWireError> {
    match text {
        Some(s) => {
            out.push(1);
            write_string(out, s, max_len)?;
        }
        None => out.push(0),
    }
    Ok(())
}

fn read_u8(cursor: &mut &[u8]) -> Result<u8, HaWireError> {
    let Some((&b, rest)) = cursor.split_first() else {
        return Err(HaWireError::Truncated);
    };
    *cursor = rest;
    Ok(b)
}

fn read_u32(cursor: &mut &[u8]) -> Result<u32, HaWireError> {
    if cursor.len() < 4 {
        return Err(HaWireError::Truncated);
    }
    let (head, rest) = cursor.split_at(4);
    let raw: [u8; 4] = head.try_into().map_err(|_| HaWireError::Truncated)?;
    *cursor = rest;
    Ok(u32::from_le_bytes(raw))
}

fn read_u64(cursor: &mut &[u8]) -> Result<u64, HaWireError> {
    if cursor.len() < 8 {
        return Err(HaWireError::Truncated);
    }
    let (head, rest) = cursor.split_at(8);
    let raw: [u8; 8] = head.try_into().map_err(|_| HaWireError::Truncated)?;
    *cursor = rest;
    Ok(u64::from_le_bytes(raw))
}

fn read_bytes(cursor: &mut &[u8], max_len: usize) -> Result<Vec<u8>, HaWireError> {
    let len = read_u32(cursor)? as usize;
    if len > max_len {
        return Err(HaWireError::TooLarge(len));
    }
    if cursor.len() < len {
        return Err(HaWireError::Truncated);
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    Ok(head.to_vec())
}

fn read_string(cursor: &mut &[u8], max_len: usize) -> Result<String, HaWireError> {
    let bytes = read_bytes(cursor, max_len)?;
    String::from_utf8(bytes).map_err(|_| HaWireError::Malformed)
}

fn read_opt_string(cursor: &mut &[u8], max_len: usize) -> Result<Option<String>, HaWireError> {
    match read_u8(cursor)? {
        0 => Ok(None),
        1 => Ok(Some(read_string(cursor, max_len)?)),
        _ => Err(HaWireError::Malformed),
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_rpc(addr: SocketAddr, req: &ClientHaRequest) -> io::Result<ClientHaResponse> {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut buf = Vec::new();
        encode_client_request(req, &mut buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        stream.write_all(&buf)?;
        stream.flush()?;

        let mut head = [0_u8; 8];
        stream.read_exact(&mut head)?;
        let len_bytes: [u8; 4] = head[4..8]
            .try_into()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        let body_len = u32::from_le_bytes(len_bytes) as usize;
        buf.clear();
        buf.extend_from_slice(&head);
        buf.resize(8 + body_len, 0);
        stream.read_exact(&mut buf[8..])?;
        decode_client_response(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    #[test]
    fn client_wire_round_trip_and_bounds() -> Result<(), Box<dyn std::error::Error>> {
        let mut buf = Vec::new();
        let req = ClientHaRequest::WriteCommit {
            payload: b"job-payload".to_vec(),
        };
        encode_client_request(&req, &mut buf)?;
        assert_eq!(decode_client_request(&buf)?, req);

        let resp = ClientHaResponse::ReadOk {
            epoch: 2,
            applied_seq: 1,
            entries: vec![CommittedEntry {
                epoch: 2,
                seq: 1,
                payload: b"job-payload".to_vec(),
            }],
        };
        encode_client_response(&resp, &mut buf)?;
        assert_eq!(decode_client_response(&buf)?, resp);

        assert_eq!(
            decode_client_request(b"BAD!0000"),
            Err(HaWireError::BadMagic)
        );
        assert_eq!(
            decode_client_response(&buf[..4]),
            Err(HaWireError::Truncated)
        );
        Ok(())
    }

    #[test]
    fn live_tcp_replication_read_barrier_auth_and_promotion()
    -> Result<(), Box<dyn std::error::Error>> {
        let key = b"unit-test-ha-mac-key-0123456789".to_vec();
        let l1 = TcpListener::bind("127.0.0.1:0")?;
        let l2 = TcpListener::bind("127.0.0.1:0")?;
        let l3 = TcpListener::bind("127.0.0.1:0")?;
        let a1 = l1.local_addr()?.to_string();
        let a2 = l2.local_addr()?.to_string();
        let a3 = l3.local_addr()?.to_string();

        let n1 = HaReplicaNode::start_with_listener(
            HaNodeConfig {
                id: "c1".into(),
                bind_addr: a1.clone(),
                peers: vec![
                    PeerEndpoint {
                        id: "c2".into(),
                        addr: a2.clone(),
                    },
                    PeerEndpoint {
                        id: "c3".into(),
                        addr: a3.clone(),
                    },
                ],
                mac_key: key.clone(),
                lease_ms: 5_000,
                heartbeat_ms: 100,
                read_wait_ms: 150,
                initial_leader: true,
                promotion_policy: HaPromotionPolicy::FollowerOnly,
                total_voters: 3,
            },
            l1,
        )?;
        let n2 = HaReplicaNode::start_with_listener(
            HaNodeConfig {
                id: "c2".into(),
                bind_addr: a2.clone(),
                peers: vec![
                    PeerEndpoint {
                        id: "c1".into(),
                        addr: a1.clone(),
                    },
                    PeerEndpoint {
                        id: "c3".into(),
                        addr: a3.clone(),
                    },
                ],
                mac_key: key.clone(),
                lease_ms: 5_000,
                heartbeat_ms: 100,
                read_wait_ms: 150,
                initial_leader: false,
                promotion_policy: HaPromotionPolicy::Manual,
                total_voters: 3,
            },
            l2,
        )?;
        let n3 = HaReplicaNode::start_with_listener(
            HaNodeConfig {
                id: "c3".into(),
                bind_addr: a3.clone(),
                peers: vec![
                    PeerEndpoint {
                        id: "c1".into(),
                        addr: a1.clone(),
                    },
                    PeerEndpoint {
                        id: "c2".into(),
                        addr: a2.clone(),
                    },
                ],
                mac_key: key.clone(),
                lease_ms: 5_000,
                heartbeat_ms: 100,
                read_wait_ms: 150,
                initial_leader: false,
                promotion_policy: HaPromotionPolicy::FollowerOnly,
                total_voters: 3,
            },
            l3,
        )?;

        // Write via Primary commits with quorum and replicates.
        let ack = client_rpc(
            n1.socket_addr(),
            &ClientHaRequest::WriteCommit {
                payload: b"hello-wal".to_vec(),
            },
        )?;
        assert_eq!(ack, ClientHaResponse::WriteAck { epoch: 1, seq: 1 });

        // Standby rejects writes with NotLeader redirect to c1.
        let redirect = client_rpc(
            n2.socket_addr(),
            &ClientHaRequest::WriteCommit {
                payload: b"wrong-target".to_vec(),
            },
        )?;
        assert_eq!(
            redirect,
            ClientHaResponse::NotLeader {
                epoch: 1,
                leader_addr: Some(a1.clone()),
            }
        );

        // ReadReplica serves causal seq=1 and returns StaleReplica for seq=2.
        let read_ok = client_rpc(n3.socket_addr(), &ClientHaRequest::ReadQuery { min_seq: 1 })?;
        assert!(matches!(
            read_ok,
            ClientHaResponse::ReadOk {
                epoch: 1,
                applied_seq: 1,
                ..
            }
        ));
        let stale = client_rpc(n3.socket_addr(), &ClientHaRequest::ReadQuery { min_seq: 2 })?;
        assert_eq!(
            stale,
            ClientHaResponse::StaleReplica {
                min_seq: 2,
                applied_seq: 1,
                leader_addr: Some(a1),
            }
        );

        // Wrong-key HaRpc frame rejected with ERR_UNAUTHORIZED.
        let mut bad_frame = Vec::new();
        encode_frame(
            &HaRpc::AppendEntries {
                epoch: 9,
                term_index: 1,
                seq: 99,
                leader_commit: 99,
                payload: b"forged".to_vec(),
            },
            b"wrong-mac-key",
            &mut bad_frame,
        )?;
        let mut stream = TcpStream::connect(n2.socket_addr())?;
        stream.write_all(&bad_frame)?;
        stream.flush()?;
        let mut head = [0_u8; 8];
        stream.read_exact(&mut head)?;
        let len_bytes: [u8; 4] = head[4..8].try_into()?;
        let body_len = u32::from_le_bytes(len_bytes) as usize;
        let mut resp_bytes = Vec::with_capacity(8 + body_len.min(MAX_PREALLOC_BYTES));
        resp_bytes.extend_from_slice(&head);
        resp_bytes.resize(8 + body_len, 0);
        stream.read_exact(&mut resp_bytes[8..])?;
        assert!(matches!(
            decode_client_response(&resp_bytes)?,
            ClientHaResponse::Error {
                code: ERR_UNAUTHORIZED,
                ..
            }
        ));
        assert_eq!(n2.epoch(), 1);
        assert_eq!(n2.applied_seq(), 1);

        // Kill Primary and promote c2 after lease expiry.
        n1.stop();
        let promoted = client_rpc(
            n2.socket_addr(),
            &ClientHaRequest::PromoteIfLeaseExpired {
                now_ms: now_epoch_ms().saturating_add(10_000),
            },
        )?;
        assert_eq!(
            promoted,
            ClientHaResponse::PromotionResult {
                promoted: true,
                epoch: 2,
                role: HaRole::Leader,
                leader_addr: Some(a2),
            }
        );
        let ack2 = client_rpc(
            n2.socket_addr(),
            &ClientHaRequest::WriteCommit {
                payload: b"after-failover".to_vec(),
            },
        )?;
        assert_eq!(ack2, ClientHaResponse::WriteAck { epoch: 2, seq: 2 });
        assert_eq!(n3.applied_seq(), 2);

        n2.stop();
        n3.stop();
        Ok(())
    }
}
