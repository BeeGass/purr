//! Opportunistic read-only peer sampling on the controller's own poller.
//! No scheduler decision, client request or journal commit waits for a poll.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::cluster::{NodeAdmin, NodeConfig};
use purr_core::federation::{Policy, valid};
use purr_core::ids::NodeIdx;
use purr_core::machine::Core;
use purr_core::msg::PROTOCOL;
use purr_core::time::Time;
use purr_net::poll::Poller;
use purr_net::sites::{
    Capacity, Directory, MAX_REPLY, Probe, SHAPES, Shape, Signed, Site, Summary, TAGS,
};
use purr_net::{Hello, Role, paths};

use crate::tokens::Keyring;

#[cfg(test)]
mod tests;

const PERIOD: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_millis(900);
const TRACKED: usize = 16384;
/// Reserved poller slots below the first client connection.
pub(super) const FIRST: u64 = 4;
pub(super) const END: u64 = FIRST + 16;

fn profile(node: &NodeConfig, partial: &mut bool) -> Shape {
    let mut tags = |prefix: &str| {
        let mut values = Vec::new();
        for feature in &node.features {
            if let Some(tag) = feature.strip_prefix(prefix) {
                if !valid(tag) {
                    *partial = true;
                } else if values.len() == TAGS {
                    *partial = true;
                    break;
                } else {
                    values.push(tag.to_owned());
                }
            }
        }
        values.sort_unstable();
        values.dedup();
        values
    };
    let devices = node.devices.iter().filter(|d| d.kind == "gpu").count() as u32;
    let gpus = node
        .counts
        .iter()
        .filter(|g| g.kind == "gpu")
        .fold(devices, |n, g| n.saturating_add(g.count));
    Shape {
        cpus: node.cpus(),
        memory_mib: node.mem_mb,
        gpus,
        datasets: tags("data_"),
        fabrics: tags("fabric_"),
    }
}

struct Local {
    sample: Summary,
    /// Built once per configuration. Live sampling never clones all node
    /// features or scans the job table.
    nodes: Vec<(NodeIdx, usize)>,
}

impl Local {
    fn new(core: &Core, now: Time) -> Self {
        let mut sample = Summary::default();
        let mut indexes = BTreeMap::new();
        let mut nodes = Vec::new();
        for i in 0..core.state().node_names.len().min(TRACKED) {
            let node = NodeIdx(i as u32);
            let Some(config) = core.node_config(node) else {
                continue;
            };
            let shape = profile(config, &mut sample.partial);
            let index = if let Some(&index) = indexes.get(&shape) {
                index
            } else {
                let index = sample.capacity.len();
                if index == SHAPES {
                    sample.partial = true;
                    continue;
                }
                indexes.insert(shape.clone(), index);
                sample.capacity.push(Capacity {
                    shape,
                    ..Capacity::default()
                });
                index
            };
            sample.capacity[index].nodes += 1;
            nodes.push((node, index));
        }
        sample.partial |= nodes.len() != core.config().nodes.len();
        let mut local = Self { sample, nodes };
        local.refresh(core, now);
        local
    }

    fn refresh(&mut self, core: &Core, now: Time) {
        self.sample.observed = now;
        self.sample.queued = core.scheduler().queued() as u64;
        for group in &mut self.sample.capacity {
            group.online = 0;
            group.idle = 0;
        }
        for &(node, index) in &self.nodes {
            if core.link(node).is_some_and(|link| link.conn.is_some())
                && core.node_status(node).admin == NodeAdmin::Up
            {
                let group = &mut self.sample.capacity[index];
                group.online += 1;
                group.idle += u32::from(core.jobs_on(node).next().is_none());
            }
        }
    }
}

struct Pull {
    probe: Probe,
    stream: UnixStream,
    bytes: Vec<u8>,
    deadline: Instant,
}

impl Pull {
    fn start(
        path: &Path,
        probe: Probe,
        poller: &Poller,
        token: u64,
        clock: Instant,
    ) -> io::Result<Self> {
        // A saturated local tunnel backlog is an unavailable peer. Never wait
        // for connect or write space inside the scheduler's event loop.
        let mut stream = purr_net::sites::connect_now(path)?;
        let mut frame = Vec::new();
        purr_net::encode(
            &Hello {
                protocol: PROTOCOL,
                role: Role::SiteSummary(probe),
            },
            &mut frame,
        );
        stream.write_all(&frame)?;
        poller.add(&stream, token, false)?;
        Ok(Self {
            probe,
            stream,
            bytes: Vec::new(),
            deadline: clock + TIMEOUT,
        })
    }

    /// One small read per turn. A corrupt length can never reserve an ordinary
    /// controller frame (up to hundreds of MiB) on this discovery path.
    fn receive(&mut self, clock: Instant) -> io::Result<Option<&[u8]>> {
        if clock >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut chunk = [0; 4096];
        let room = (MAX_REPLY + 4 - self.bytes.len()).min(chunk.len());
        match self.stream.read(&mut chunk[..room]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => self.bytes.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        let Some(header) = self.bytes.first_chunk::<4>() else {
            return Ok(None);
        };
        let size = u32::from_le_bytes(*header) as usize;
        if size == 0 || size > MAX_REPLY || self.bytes.len() > size + 4 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((self.bytes.len() == size + 4).then_some(&self.bytes[4..]))
    }
}

struct Cached {
    sample: Summary,
    initial_age: u64,
    received: Instant,
}

impl Cached {
    fn current(&self, now: Time, clock: Instant) -> Option<(Summary, u64)> {
        let elapsed = clock.saturating_duration_since(self.received).as_millis() as u64;
        let age = self
            .sample
            .age(now, self.initial_age.saturating_add(elapsed))?;
        Some((self.sample.clone(), age))
    }
}

struct Peer {
    name: String,
    cached: Option<Cached>,
    active: Option<Pull>,
    reachable: Option<bool>,
}

impl Peer {
    fn snapshot(&mut self, now: Time, clock: Instant) -> Site {
        let sample = self.cached.as_ref().and_then(|c| c.current(now, clock));
        if sample.is_none() {
            self.cached = None;
        }
        Site {
            name: self.name.clone(),
            sample,
            reachable: self.reachable,
        }
    }

    fn failed(&mut self) {
        self.active = None;
        self.reachable = Some(false);
    }
}

pub(super) struct Exchange {
    local: Option<Local>,
    peers: Vec<Peer>,
    refresh: Option<Instant>,
}

impl Exchange {
    /// Replacing this object on reload closes every in-flight descriptor,
    /// invalidating outstanding challenges and all cached observations.
    pub(super) fn new(core: &Core, now: Time) -> Self {
        let cfg = core.config();
        let Some(policy) = &cfg.params.federation else {
            return Self {
                local: None,
                peers: Vec::new(),
                refresh: None,
            };
        };
        let peers = policy
            .sites
            .iter()
            .filter(|name| **name != cfg.name)
            .take(15)
            .map(|name| Peer {
                name: name.clone(),
                cached: None,
                active: None,
                reachable: None,
            })
            .collect();
        Self {
            local: Some(Local::new(core, now)),
            peers,
            refresh: Some(Instant::now()),
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let next = self.refresh?;
        Some(
            self.peers
                .iter()
                .filter_map(|p| p.active.as_ref().map(|a| a.deadline))
                .fold(next, Instant::min),
        )
    }

    pub(super) fn tick(
        &mut self,
        core: &Core,
        key: Option<&Keyring>,
        dir: &Path,
        poller: &Poller,
        now: Time,
    ) {
        let Some(next) = self.refresh else { return };
        let clock = Instant::now();
        for peer in &mut self.peers {
            if peer
                .active
                .as_ref()
                .is_some_and(|pull| pull.deadline <= clock)
            {
                peer.failed();
            }
        }
        if clock < next {
            return;
        }
        self.refresh = Some(clock + PERIOD);
        let cfg = core.config();
        let (Some(policy), Some(key), Some(local)) = (&cfg.params.federation, key, &mut self.local)
        else {
            return;
        };
        local.refresh(core, now);
        for (index, peer) in self.peers.iter_mut().enumerate() {
            let socket = paths::cluster(dir, &peer.name);
            let probe = Probe::new(key.key(), policy, &cfg.name, &peer.name, now);
            peer.active = probe
                .and_then(|q| Pull::start(&socket, q, poller, FIRST + index as u64, clock).ok());
            if peer.active.is_none() {
                peer.failed();
            }
        }
    }

    pub(super) fn ready(&mut self, token: u64, key: Option<&Keyring>, now: Time) {
        let Some(peer) = self.peers.get_mut((token - FIRST) as usize) else {
            return;
        };
        let Some(pull) = &mut peer.active else { return };
        let clock = Instant::now();
        let probe = pull.probe;
        let result = match pull.receive(clock) {
            Ok(None) => return,
            Ok(Some(frame)) => key.and_then(|key| probe.verify(key.key(), frame, now)),
            Err(_) => None,
        };
        let Some((sample, initial_age)) = result else {
            return peer.failed();
        };
        peer.cached = Some(Cached {
            sample,
            initial_age,
            received: clock,
        });
        peer.reachable = Some(true);
        peer.active = None;
    }

    pub(super) fn answer(
        &self,
        probe: Probe,
        key: &[u8],
        policy: &Policy,
        own: &str,
        now: Time,
    ) -> Option<Signed> {
        probe.answer(key, policy, own, now, &self.local.as_ref()?.sample)
    }

    pub(super) fn directory(
        &mut self,
        policy: &Policy,
        source: &str,
        include: bool,
        now: Time,
    ) -> Directory {
        let mut sites = Vec::new();
        if include {
            let clock = Instant::now();
            if let Some(local) = &self.local {
                let sample = local
                    .sample
                    .age(now, 0)
                    .map(|age| (local.sample.clone(), age));
                sites.push(Site {
                    name: source.into(),
                    reachable: Some(true),
                    sample,
                });
            }
            sites.extend(self.peers.iter_mut().map(|p| p.snapshot(now, clock)));
            sites.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        }
        Directory {
            source: source.into(),
            policy: policy.clone(),
            sites,
        }
    }
}
