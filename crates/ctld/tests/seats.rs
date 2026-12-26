//! Connections and the descriptors they take. A test binary of its own, because it lowers the
//! limit on open files, which is the whole process's.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{Cluster, vouched};
use purr_core::view::Query;
use purr_net::{ClientMsg, Conn, Role, ServerMsg};
use rustix::process::{Resource, Rlimit, setrlimit};

#[test]
fn a_seat_is_that_of_the_user_a_connection_turns_out_to_belong_to() {
    let few = Rlimit {
        current: Some(256),
        maximum: Some(256),
    };
    setrlimit(Resource::Nofile, few).unwrap();
    let cluster = Cluster::start();
    // A user of another host, as the tunnel brings them.
    let other = rustix::process::geteuid().as_raw() + 1;
    let ask = || {
        let mut conn = Conn::new(vouched(&cluster, Role::Client, other, false));
        let ping = ClientMsg::Query(Query::Ping);
        let served = conn.send(&ping).is_ok() && matches!(conn.recv::<ServerMsg>(), Ok(Some(_)));
        (conn, served)
    };
    // Each gives its seat back when it goes.
    for turn in 0..400 {
        assert!(ask().1, "connection {turn}");
    }
    cluster.client().ping();
    // And they have a quarter of the seats, 48 of 192, at most.
    let open: Vec<_> = (0..80).map(|_| ask()).collect();
    assert_eq!(open.iter().filter(|(_, served)| *served).count(), 48);
    cluster.client().ping();
}
