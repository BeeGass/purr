//! The network between the controller and everybody else: connections that are made, delay
//! what they carry, break and close.

use purr_core::ids::ConnId;
use purr_core::time::Span;

use super::{Action, Msg, Peer, Wire, World, ctl};

impl World<'_> {
    /// Opens a connection to the controller, if there is one to be reached.
    pub(super) fn connect(&mut self, peer: Peer) -> Option<ConnId> {
        let ctl = self.ctl.as_mut()?;
        self.conns += 1;
        let conn = ConnId(self.conns);
        let side = match peer {
            Peer::Node(_) => ctl::Side::Joining,
            Peer::Client(_) => ctl::Side::Client,
        };
        ctl.conns.insert(conn, side);
        let wire = Wire {
            peer,
            cut_to_ctl: false,
            cut_to_peer: false,
            last_to_ctl: self.now,
            last_to_peer: self.now,
        };
        self.wires.insert(conn, wire);
        Some(conn)
    }

    fn latency(&mut self) -> Span {
        Span(if self.rng.percent(96) {
            self.rng.range(0, 3)
        } else {
            self.rng.range(3, 400)
        })
    }

    pub(super) fn send(&mut self, conn: ConnId, to_ctl: bool, msg: Msg) {
        let delay = self.latency();
        let arrives = self.now + delay;
        let Some(wire) = self.wires.get_mut(&conn) else {
            return;
        };
        let (cut, last) = if to_ctl {
            (wire.cut_to_ctl, &mut wire.last_to_ctl)
        } else {
            (wire.cut_to_peer, &mut wire.last_to_peer)
        };
        if cut {
            return;
        }
        *last = arrives.max(*last);
        let at = *last;
        self.at(at, Action::Deliver { conn, to_ctl, msg });
    }

    pub(super) fn deliver(&mut self, conn: ConnId, to_ctl: bool, msg: Msg) {
        let Some(wire) = self.wires.get(&conn) else {
            return;
        };
        if to_ctl {
            if !wire.cut_to_ctl {
                self.ctl_receive(conn, msg);
            }
        } else if !wire.cut_to_peer {
            match (wire.peer, msg) {
                (Peer::Node(n), Msg::Ctl(msg)) if self.nodes[n].conn == Some(conn) => {
                    self.node_receive(n, *msg);
                }
                (Peer::Client(c), Msg::Reply(reply))
                    if self.clients.get(c).is_some_and(|c| c.conn == Some(conn)) =>
                {
                    self.client_reply(c, *reply);
                }
                _ => {}
            }
        }
    }

    /// Breaks a connection: each direction stops now or a little later, and both ends
    /// find out some time after that, not necessarily together.
    pub(super) fn break_wire(&mut self, conn: ConnId) {
        let which = self.rng.weighted(&[60, 20, 20]);
        let Some(wire) = self.wires.get_mut(&conn) else {
            return;
        };
        wire.cut_to_ctl |= which != 1;
        wire.cut_to_peer |= which != 2;
        for at_ctl in [true, false] {
            let delay = Span(if self.rng.percent(80) {
                self.rng.range(0, 1_000)
            } else {
                self.rng.range(1_000, 120_000)
            });
            self.later(delay, Action::Notice { conn, at_ctl });
        }
    }

    /// The peer closes its end or dies: it hears nothing more, and the controller learns
    /// of it after what was sent has arrived.
    pub(super) fn peer_closes(&mut self, conn: ConnId) {
        let delay = self.latency();
        let Some(wire) = self.wires.get_mut(&conn) else {
            return;
        };
        wire.cut_to_peer = true;
        let at = wire.last_to_ctl.max(self.now) + delay;
        self.at(at, Action::Notice { conn, at_ctl: true });
    }

    /// The controller closes its end.
    pub(super) fn ctl_closes(&mut self, conn: ConnId) {
        let delay = self.latency();
        let Some(wire) = self.wires.get_mut(&conn) else {
            return;
        };
        wire.cut_to_ctl = true;
        let at = wire.last_to_peer.max(self.now) + delay;
        self.at(
            at,
            Action::Notice {
                conn,
                at_ctl: false,
            },
        );
    }

    pub(super) fn notice(&mut self, conn: ConnId, at_ctl: bool) {
        let Some(wire) = self.wires.get_mut(&conn) else {
            return;
        };
        // Whatever one end noticed, the connection is now dead both ways.
        if at_ctl {
            wire.cut_to_ctl = true;
            wire.cut_to_peer = true;
            self.ctl_notice(conn);
        } else {
            let peer = wire.peer;
            wire.cut_to_ctl = true;
            wire.cut_to_peer = true;
            let at = self.now + Span(1);
            self.at(at, Action::Notice { conn, at_ctl: true });
            match peer {
                Peer::Node(n) if self.nodes[n].conn == Some(conn) => {
                    self.nodes[n].disconnected();
                    self.reconnect(n);
                }
                Peer::Client(c) if self.clients.get(c).is_some_and(|c| c.conn == Some(conn)) => {
                    self.client_notice(c);
                }
                Peer::Node(_) | Peer::Client(_) => {}
            }
        }
    }
}
