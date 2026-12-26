//! What there is besides the controller: node daemons and their spools, the network, and the
//! effects of the controller as the specification names them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use purr_core::job::NodeEnd;

use crate::Res;
use crate::tla::{R, report_tla, set, tla_bool};

/// A node daemon with its spool and shepherds.
#[derive(Default)]
pub(super) struct Daemon {
    pub(super) up: bool,
    pub(super) open: BTreeSet<R>,
    /// Exit records: how each run ended and with what exit code.
    pub(super) done: BTreeMap<R, (NodeEnd, u8)>,
    /// Killed runs that will report their client gone.
    pub(super) blamed: BTreeSet<R>,
    /// Killed runs that will report that they left to make room.
    pub(super) leaving: BTreeSet<R>,
    pub(super) shep: BTreeSet<R>,
    pub(super) todo: BTreeSet<R>,
    pub(super) frozen: BTreeSet<R>,
    pub(super) killed: BTreeSet<R>,
    pub(super) sent: BTreeSet<R>,
    pub(super) epoch: u8,
    pub(super) boot: u8,
}

pub(super) enum Order {
    Launch(R),
    /// With the name of the cause, which the node acts on.
    End(R, &'static str),
    Freeze(R, bool),
    Limit,
    Confirm(R),
}

pub(super) enum Up {
    Hello {
        epoch: u8,
        boot: u8,
        running: Vec<R>,
        finished: Vec<(R, NodeEnd, u8)>,
    },
    Report(R, NodeEnd, u8),
}

impl Up {
    pub(super) fn tla(&self) -> Res<String> {
        Ok(match self {
            Self::Hello {
                epoch,
                boot,
                running,
                finished,
            } => {
                let finished: Res<Vec<String>> = finished
                    .iter()
                    .map(|&(r, e, code)| report_tla(r, e, code))
                    .collect();
                format!(
                    "[m |-> \"hello\", epoch |-> {epoch}, boot |-> {boot}, running |-> {}, \
                     finished |-> {}]",
                    set(running.iter().map(|r| r.tla())),
                    set(finished?)
                )
            }
            Self::Report(r, end, code) => {
                format!(
                    "[m |-> \"report\", rep |-> {}]",
                    report_tla(*r, *end, *code)?
                )
            }
        })
    }
}

#[derive(Default)]
pub(super) struct Net {
    pub(super) conn: u32,
    pub(super) last: u32,
    pub(super) cut: bool,
    pub(super) down: VecDeque<Order>,
    pub(super) up: VecDeque<(u32, Up)>,
}

/// An effect in the terms of the specification.
#[derive(Clone)]
pub(super) enum Eff {
    Accept(usize, u32),
    Send(usize, Sent),
    Record {
        r: R,
        s: &'static str,
        last: bool,
    },
    Reply {
        op: &'static str,
        j: u32,
        a: u32,
        ok: bool,
    },
    Submitted(u32),
    Finished {
        r: R,
        s: &'static str,
    },
}

#[derive(Clone, Copy)]
pub(super) enum Sent {
    Launch(R),
    End(R, &'static str),
    Freeze(R, bool),
    Limit(R),
    Confirm(R),
}

impl Eff {
    pub(super) fn tla(&self) -> String {
        match *self {
            Self::Accept(n, c) => format!("[f |-> \"accept\", n |-> {}, c |-> {c}]", n + 1),
            Self::Send(n, m) => {
                let m = match m {
                    Sent::Launch(r) => format!("[m |-> \"launch\", r |-> {}]", r.tla()),
                    Sent::End(r, c) => format!("[m |-> \"end\", r |-> {}, c |-> \"{c}\"]", r.tla()),
                    Sent::Freeze(r, on) => format!(
                        "[m |-> \"freeze\", r |-> {}, on |-> {}]",
                        r.tla(),
                        tla_bool(on)
                    ),
                    Sent::Limit(r) => format!("[m |-> \"limit\", r |-> {}]", r.tla()),
                    Sent::Confirm(r) => format!("[m |-> \"confirm\", r |-> {}]", r.tla()),
                };
                format!("[f |-> \"send\", n |-> {}, m |-> {m}]", n + 1)
            }
            Self::Record { r, s, last } => format!(
                "[f |-> \"record\", j |-> {}, a |-> {}, s |-> \"{s}\", last |-> {}]",
                r.j,
                r.a,
                tla_bool(last)
            ),
            Self::Reply { op, j, a, ok } => format!(
                "[f |-> \"reply\", op |-> \"{op}\", j |-> {j}, a |-> {a}, ok |-> {}]",
                tla_bool(ok)
            ),
            Self::Submitted(j) => format!("[f |-> \"submitted\", j |-> {j}]"),
            Self::Finished { r, s } => {
                format!(
                    "[f |-> \"finished\", j |-> {}, a |-> {}, s |-> \"{s}\"]",
                    r.j, r.a
                )
            }
        }
    }
}

pub(super) struct Batch {
    /// Length of the log once it is stored.
    pub(super) log: usize,
    pub(super) eff: Vec<Eff>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Client {
    None,
    Here,
    Gone,
}

#[derive(Default)]
pub(super) struct Budget {
    pub(super) crash: u32,
    pub(super) cut: u32,
    pub(super) dcrash: u32,
    pub(super) reboot: u32,
    pub(super) spool: u32,
    pub(super) badlaunch: u32,
    pub(super) cancel: u32,
    pub(super) requeue: u32,
    pub(super) die: u32,
    pub(super) admin: u32,
    pub(super) suspend: u32,
}
