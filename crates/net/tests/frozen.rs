//! What every version must encode alike, so that different versions can tell each other apart
//! and an upgrade does not end running jobs. A change that breaks these bytes breaks that.

use purr_core::ids::JobId;
use purr_core::msg::{CtlMsg, Hardware, NodeHello};
use purr_net::{ClientMsg, ControlOperation, Hello, Role, ServerMsg, encode};
use serde::Serialize;

fn framed(message: &impl Serialize) -> Vec<u8> {
    let mut frame = Vec::new();
    encode(message, &mut frame);
    frame
}

/// A frame with this body: a little-endian length, then the bytes.
fn frame(body: &[u8]) -> Vec<u8> {
    let mut frame = u32::try_from(body.len()).map_or(Vec::new(), |n| n.to_le_bytes().to_vec());
    frame.extend_from_slice(body);
    frame
}

#[test]
fn administrative_orders_keep_their_tags_and_text_replies() {
    for (old, tag, op, index) in [
        (ClientMsg::Reconfigure, 3, ControlOperation::Reconfigure, 0),
        (ClientMsg::Shutdown, 4, ControlOperation::Shutdown, 1),
        (ClientMsg::ResetStats, 6, ControlOperation::ResetStats, 2),
    ] {
        assert_eq!(framed(&old), frame(&[tag]));
        assert_eq!(framed(&ClientMsg::DetailedControl(op)), frame(&[13, index]));
    }
    assert_eq!(framed(&ServerMsg::Done(Ok(()))), frame(&[3, 0]));
    assert_eq!(
        framed(&ServerMsg::Done(Err("no".into()))),
        frame(&[3, 1, 2, b'n', b'o'])
    );
}

#[test]
fn the_first_frame_of_every_role() {
    let hello = |protocol, role| framed(&Hello { protocol, role });
    assert_eq!(hello(1, Role::Client), frame(&[1, 0]));
    assert_eq!(hello(1, Role::Node), frame(&[1, 1]));
    assert_eq!(hello(1, Role::Step), frame(&[1, 2]));
    // Numbers are little-endian base 128.
    assert_eq!(
        hello(1, Role::Holder(JobId(300))),
        frame(&[1, 3, 0xac, 0x02])
    );
    assert_eq!(hello(300, Role::Client), frame(&[0xac, 0x02, 0]));
}

#[test]
fn the_answers_that_another_version_reads() {
    let wrong = ServerMsg::WrongVersion {
        protocol: 2,
        version: "0.2.0".into(),
    };
    assert_eq!(framed(&wrong), frame(b"\x00\x02\x050.2.0"));
    let refused = CtlMsg::Refused("no".into());
    assert_eq!(framed(&refused), frame(b"\x01\x02no"));
    // What the holder of an interactive job hears.
    assert_eq!(framed(&true), frame(&[1]));
    assert_eq!(framed(&false), frame(&[0]));
}

#[test]
fn credentials_are_distinct_from_plugin_messages() {
    assert_eq!(framed(&ServerMsg::Note("x".into())), frame(&[4, 1, b'x']));
    assert_eq!(framed(&ServerMsg::Token("x".into())), frame(&[5, 1, b'x']));
}

#[test]
fn a_node_introduces_itself_by_name_first() {
    let hello = NodeHello {
        name: "node7".into(),
        version: "0.1.0".into(),
        epoch: [0; 16],
        hardware: Hardware::default(),
        running: Vec::new(),
        finished: Vec::new(),
    };
    let body = &framed(&hello)[4..];
    assert!(body.starts_with(b"\x05node7"), "{body:?}");
}
