//! What PMI-1 and PMI-2 mean: the key-value space of a step with its fences, the attributes of
//! the node and the published names, for the tasks of one node. Commands go in; what to tell
//! which task, and what to tell the client of the step, comes out. Answers are those that Slurm
//! gives, where clients can tell them apart.

use std::collections::BTreeMap;
use std::fmt::Write;

use purr_core::mpi::{Down, NameOp, Up};

use super::proto::Setup;
use super::wire::{self, Command};

/// The longest key and value that are taken. Clients are told of 64 and 1024 bytes.
const KEY: usize = 1024;
const VALUE: usize = 8192;
/// The most that the key-value space holds.
const SPACE: usize = 64 << 20;
/// The most questions of one task that wait for an answer.
const WAITING: usize = 64;
/// The most of a message of a rank that is kept.
const MESSAGE: usize = 1024;

/// What a fence carries from one node.
type Pairs = Vec<(Vec<u8>, Vec<u8>)>;

/// What is to be done for what was heard.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Act {
    /// Bytes for a task, by its position on the node.
    Say(u32, Vec<u8>),
    /// For the client of the step.
    Up(Up),
}

/// The key-value space and the rest, for one node of one step.
#[derive(Debug)]
pub(super) struct Server {
    /// Job and step, which is the name of the key-value space.
    id: String,
    size: u32,
    /// The number of the first task here, and how many there are.
    first: u32,
    count: u32,
    node: u32,
    /// The nodes with tasks.
    among: Vec<u32>,
    mapping: String,
    space: BTreeMap<Vec<u8>, Vec<u8>>,
    bytes: usize,
    /// What was put here since the last fence.
    fresh: BTreeMap<Vec<u8>, Vec<u8>>,
    attributes: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Tasks that wait for an attribute to be put.
    wanted: Vec<(u32, Command)>,
    /// The tasks at the fence, with their commands.
    fenced: BTreeMap<u32, Command>,
    /// The fence has gone to the client, which answers with all nodes' data.
    sent: bool,
    data: Vec<u8>,
    /// Questions about names, by their tag.
    asked: BTreeMap<u32, (u32, Command)>,
    tag: u32,
}

/// `PMI_process_mapping`: runs of nodes with as many tasks each.
fn mapping(nodes: &[(String, u32, u32)]) -> String {
    let mut runs: Vec<(usize, usize, u32)> = Vec::new();
    for (i, &(.., tasks)) in nodes.iter().enumerate() {
        match runs.last_mut() {
            Some((_, number, each)) if *each == tasks => *number += 1,
            _ => runs.push((i, 1, tasks)),
        }
    }
    let mut out = "(vector".to_owned();
    for (start, number, each) in runs {
        // Writing into a string cannot fail.
        let _ = write!(out, ",({start},{number},{each})");
    }
    out + ")"
}

/// An answer to a command, in its protocol and for its thread.
fn answer(task: u32, command: &Command, name: &str, args: &[(&str, &[u8])]) -> Act {
    let thread = command.get("thrid");
    Act::Say(task, wire::reply(command.two, name, args, thread))
}

/// The same with nothing but `rc=0`.
fn done(task: u32, command: &Command, name: &str) -> Act {
    answer(task, command, name, &[("rc", b"0")])
}

/// Refuses a command, which tells the client what failed rather than leaving it waiting.
fn refuse(task: u32, command: &Command, name: &str, why: &str) -> Act {
    let key = if command.two { "errmsg" } else { "msg" };
    answer(task, command, name, &[("rc", b"1"), (key, why.as_bytes())])
}

/// A task's words as text, as long as they are worth keeping.
fn text(bytes: &[u8]) -> String {
    let bytes = &bytes[..bytes.len().min(MESSAGE)];
    String::from_utf8_lossy(bytes).into_owned()
}

impl Server {
    pub(super) fn new(setup: &Setup) -> Self {
        let (first, count) = setup.here();
        Self {
            id: setup.id(),
            size: setup.size(),
            first,
            count,
            node: setup.node,
            among: setup.busy(),
            mapping: mapping(&setup.nodes),
            space: BTreeMap::new(),
            bytes: 0,
            fresh: BTreeMap::new(),
            attributes: BTreeMap::new(),
            wanted: Vec::new(),
            fenced: BTreeMap::new(),
            sent: false,
            data: Vec::new(),
            asked: BTreeMap::new(),
            tag: 0,
        }
    }

    /// What task `task` of this node asks.
    pub(super) fn command(&mut self, task: u32, command: Command, out: &mut Vec<Act>) {
        let c = &command;
        match (c.two, c.name.as_slice()) {
            (false, b"init") => out.push(Self::init(task, c)),
            (false, b"get_maxes") => {
                let maxes: &[(&str, &[u8])] = &[
                    ("rc", b"0"),
                    ("kvsname_max", b"256"),
                    ("keylen_max", b"64"),
                    ("vallen_max", b"1024"),
                ];
                out.push(answer(task, c, "maxes", maxes));
            }
            (false, b"get_universe_size") => {
                let size = self.size.to_string();
                let args: &[(&str, &[u8])] = &[("rc", b"0"), ("size", size.as_bytes())];
                out.push(answer(task, c, "universe_size", args));
            }
            (false, b"get_appnum") => {
                let args: &[(&str, &[u8])] = &[("rc", b"0"), ("appnum", b"-1")];
                out.push(answer(task, c, "appnum", args));
            }
            (false, b"get_my_kvsname") => {
                let args: &[(&str, &[u8])] = &[("rc", b"0"), ("kvsname", self.id.as_bytes())];
                out.push(answer(task, c, "my_kvsname", args));
            }
            (false, b"put") => out.push(self.put(task, c, "put_result")),
            (false, b"get") => out.push(self.get(task, c, "get_result")),
            (false, b"barrier_in") | (true, b"kvs-fence") => self.fence(task, command, out),
            (false, b"finalize") => out.push(done(task, c, "finalize_ack")),
            (false, b"publish_name") => {
                let port = text(c.get("port").unwrap_or_default());
                self.name(task, command, "service", NameOp::Publish(port), out);
            }
            (false, b"unpublish_name") => {
                self.name(task, command, "service", NameOp::Unpublish, out);
            }
            (false, b"lookup_name") => self.name(task, command, "service", NameOp::Lookup, out),
            (false, b"spawn") => {
                // One command for each that is spawned; the answer comes after the last.
                if c.number("spawnssofar") >= c.number("totspawns") {
                    let why = "not_supported";
                    let args: &[(&str, &[u8])] = &[("rc", b"-1"), ("msg", why.as_bytes())];
                    out.push(answer(task, c, "spawn_result", args));
                }
            }
            (_, b"abort") => self.abort(task, c, out),
            (true, b"fullinit") => out.push(self.full_init(task, c)),
            (true, b"job-getid") => {
                let args: &[(&str, &[u8])] = &[("rc", b"0"), ("jobid", self.id.as_bytes())];
                out.push(answer(task, c, "job-getid-response", args));
            }
            (true, b"info-getjobattr") => {
                let found = c.get("key").and_then(|k| self.job_attribute(k));
                out.push(Self::found(task, c, "info-getjobattr-response", found));
            }
            (true, b"info-putnodeattr") => self.put_attribute(task, c, out),
            (true, b"info-getnodeattr") => self.get_attribute(task, command, out),
            (true, b"kvs-put") => out.push(self.put(task, c, "kvs-put-response")),
            (true, b"kvs-get") => out.push(self.get(task, c, "kvs-get-response")),
            (true, b"finalize") => out.push(done(task, c, "finalize-response")),
            (true, b"name-publish") => {
                let port = text(c.get("port").unwrap_or_default());
                self.name(task, command, "name", NameOp::Publish(port), out);
            }
            (true, b"name-unpublish") => {
                self.name(task, command, "name", NameOp::Unpublish, out);
            }
            (true, b"name-lookup") => self.name(task, command, "name", NameOp::Lookup, out),
            (two, name) => {
                // Spawning and connecting jobs among them. An answer by the name that the
                // client waits for lets it fail instead of wait.
                let plain = name.len() <= 64
                    && name
                        .iter()
                        .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
                let name = if plain { text(name) } else { String::new() };
                let response = if two {
                    format!("{name}-response")
                } else {
                    "unsupported".to_owned()
                };
                out.push(refuse(task, c, &response, "not_supported"));
            }
        }
    }

    fn init(task: u32, c: &Command) -> Act {
        let (rc, version, sub): (&str, &str, &str) = match c.number("pmi_version") {
            Some(1) => ("0", "1", "1"),
            Some(2) => ("0", "2", "0"),
            _ => ("-1", "1", "1"),
        };
        let args: &[(&str, &[u8])] = &[
            ("rc", rc.as_bytes()),
            ("pmi_version", version.as_bytes()),
            ("pmi_subversion", sub.as_bytes()),
        ];
        answer(task, c, "response_to_init", args)
    }

    /// PMI-2's second greeting. The rank is the one of the socket, whatever the client says.
    fn full_init(&self, task: u32, c: &Command) -> Act {
        let rank = (self.first + task).to_string();
        let size = self.size.to_string();
        let args: &[(&str, &[u8])] = &[
            ("rc", b"0"),
            ("pmi-version", b"2"),
            ("pmi-subversion", b"0"),
            ("rank", rank.as_bytes()),
            ("size", size.as_bytes()),
            ("appnum", b"-1"),
            ("debugged", b"FALSE"),
            ("pmiverbose", b"FALSE"),
        ];
        answer(task, c, "fullinit-response", args)
    }

    /// What the job says about itself, which no task can put.
    fn job_attribute(&self, key: &[u8]) -> Option<Vec<u8>> {
        match key {
            b"PMI_process_mapping" => Some(self.mapping.clone().into_bytes()),
            b"universeSize" => Some(self.size.to_string().into_bytes()),
            _ => None,
        }
    }

    /// A PMI-2 answer to a question that may find nothing.
    fn found(task: u32, c: &Command, name: &str, value: Option<Vec<u8>>) -> Act {
        match value {
            Some(value) => {
                let args: &[(&str, &[u8])] = &[("rc", b"0"), ("found", b"TRUE"), ("value", &value)];
                answer(task, c, name, args)
            }
            None => answer(task, c, name, &[("rc", b"0"), ("found", b"FALSE")]),
        }
    }

    fn put(&mut self, task: u32, c: &Command, name: &str) -> Act {
        let (Some(key), Some(value)) = (c.get("key"), c.get("value")) else {
            return refuse(task, c, name, "key_and_value_needed");
        };
        if key.is_empty() || key.len() > KEY || value.len() > VALUE {
            return refuse(task, c, name, "too_long");
        }
        let (key, value) = (key.to_vec(), value.to_vec());
        if !self.store(key.clone(), value.clone()) {
            return refuse(task, c, name, "key_value_space_full");
        }
        self.fresh.insert(key, value);
        done(task, c, name)
    }

    /// Keeps a pair if there is room.
    fn store(&mut self, key: Vec<u8>, value: Vec<u8>) -> bool {
        let old = self.space.get(&key).map_or(0, |v| key.len() + v.len());
        let bytes = self.bytes - old + key.len() + value.len();
        if bytes > SPACE {
            return false;
        }
        self.bytes = bytes;
        self.space.insert(key, value);
        true
    }

    fn get(&self, task: u32, c: &Command, name: &str) -> Act {
        let key = c.get("key").unwrap_or_default();
        let value = self
            .job_attribute(key)
            .or_else(|| self.space.get(key).cloned());
        if c.two {
            return Self::found(task, c, name, value);
        }
        match value {
            Some(value) => answer(task, c, name, &[("rc", b"0"), ("value", &value)]),
            None => answer(task, c, name, &[("rc", b"1")]),
        }
    }

    fn put_attribute(&mut self, task: u32, c: &Command, out: &mut Vec<Act>) {
        let name = "info-putnodeattr-response";
        let (Some(key), Some(value)) = (c.get("key"), c.get("value")) else {
            out.push(refuse(task, c, name, "key_and_value_needed"));
            return;
        };
        let bytes = self.bytes + key.len() + value.len();
        if key.len() > KEY || value.len() > VALUE || bytes > SPACE {
            out.push(refuse(task, c, name, "too_long"));
            return;
        }
        // What is replaced is still counted: nobody replaces megabytes of attributes.
        self.bytes = bytes;
        let (key, value) = (key.to_vec(), value.to_vec());
        out.push(done(task, c, name));
        let name = "info-getnodeattr-response";
        for (task, waiting) in self
            .wanted
            .extract_if(.., |(_, w)| w.get("key") == Some(key.as_slice()))
        {
            out.push(Self::found(task, &waiting, name, Some(value.clone())));
        }
        self.attributes.insert(key, value);
    }

    fn get_attribute(&mut self, task: u32, c: Command, out: &mut Vec<Act>) {
        let name = "info-getnodeattr-response";
        let key = c.get("key").unwrap_or_default();
        match self.attributes.get(key) {
            Some(value) => out.push(Self::found(task, &c, name, Some(value.clone()))),
            None if c.get("wait") == Some(&b"TRUE"[..]) => {
                if self.wanted.iter().filter(|w| w.0 == task).count() < WAITING {
                    self.wanted.push((task, c));
                } else {
                    out.push(refuse(task, &c, name, "too_many_waiting"));
                }
            }
            None => out.push(Self::found(task, &c, name, None)),
        }
    }

    fn fence(&mut self, task: u32, command: Command, out: &mut Vec<Act>) {
        self.fenced.insert(task, command);
        if self.sent || (self.fenced.len() as u32) < self.count {
            return;
        }
        if self.among.iter().all(|&n| n == self.node) {
            self.fresh.clear();
            return self.release(out);
        }
        let pairs: Pairs = std::mem::take(&mut self.fresh).into_iter().collect();
        let data = postcard::to_stdvec(&pairs).unwrap_or_default();
        self.sent = true;
        out.push(Act::Up(Up::Fence {
            group: Vec::new(),
            among: self.among.clone(),
            data,
        }));
    }

    /// Lets the tasks at the fence go on.
    fn release(&mut self, out: &mut Vec<Act>) {
        for (task, command) in std::mem::take(&mut self.fenced) {
            let name = if command.two {
                "kvs-fence-response"
            } else {
                "barrier_out"
            };
            out.push(done(task, &command, name));
        }
    }

    fn name(&mut self, task: u32, command: Command, key: &str, op: NameOp, out: &mut Vec<Act>) {
        let waiting = self.asked.values().filter(|a| a.0 == task).count();
        let name = command.get(key).filter(|n| !n.is_empty() && n.len() <= KEY);
        let Some(name) = name.filter(|_| waiting < WAITING).map(text) else {
            let response = response_of(&command);
            out.push(refuse(task, &command, &response, "bad_service_name"));
            return;
        };
        self.tag = self.tag.wrapping_add(1);
        self.asked.insert(self.tag, (task, command));
        out.push(Act::Up(Up::Name {
            tag: self.tag,
            name,
            op,
        }));
    }

    fn abort(&mut self, task: u32, c: &Command, out: &mut Vec<Act>) {
        let message = ["message", "msg", "error_msg"];
        let message = message.into_iter().find_map(|k| c.get(k));
        out.push(Act::Up(Up::Abort {
            rank: self.first + task,
            code: None,
            why: text(message.unwrap_or_default()),
        }));
    }

    /// What the client of the step answers.
    pub(super) fn down(&mut self, down: Down, out: &mut Vec<Act>) {
        match down {
            Down::Fence { group, data, more } if group.is_empty() && self.sent => {
                if self.data.len() + data.len() <= 2 * SPACE {
                    self.data.extend_from_slice(&data);
                }
                if !more {
                    let data = std::mem::take(&mut self.data);
                    self.learn(&data);
                    self.sent = false;
                    self.release(out);
                }
            }
            Down::Name { tag, port } => {
                let Some((task, command)) = self.asked.remove(&tag) else {
                    return;
                };
                let response = response_of(&command);
                let lookup = matches!(command.name.as_slice(), b"lookup_name" | b"name-lookup");
                out.push(match port {
                    Some(port) if lookup => {
                        let port = port.as_bytes();
                        let mut args: Vec<(&str, &[u8])> =
                            vec![("rc", b"0"), ("info", b"ok"), ("port", port)];
                        // In PMI-2 MPICH 3 reads `value` and MPICH 4 reads `port`.
                        if command.two {
                            args.push(("value", port));
                        }
                        answer(task, &command, &response, &args)
                    }
                    Some(_) => answer(task, &command, &response, &[("rc", b"0"), ("info", b"ok")]),
                    None => refuse(task, &command, &response, "no_such_service_or_taken"),
                });
            }
            _ => {}
        }
    }

    /// Takes over what the nodes have put.
    fn learn(&mut self, mut data: &[u8]) {
        while let Ok((pairs, rest)) = postcard::take_from_bytes::<Pairs>(data) {
            for (key, value) in pairs {
                if key.len() <= KEY && value.len() <= VALUE {
                    self.store(key, value);
                }
            }
            data = rest;
        }
    }

    /// Task `task` has closed its connection.
    pub(super) fn gone(&mut self, task: u32) {
        self.wanted.retain(|w| w.0 != task);
        self.asked.retain(|_, a| a.0 != task);
    }
}

/// The name of the answer to a question about a published name.
fn response_of(command: &Command) -> String {
    let name = command.name.as_slice();
    match name {
        b"publish_name" => "publish_result".to_owned(),
        b"unpublish_name" => "unpublish_result".to_owned(),
        b"lookup_name" => "lookup_result".to_owned(),
        _ => format!("{}-response", text(name)),
    }
}

#[cfg(test)]
mod tests;
