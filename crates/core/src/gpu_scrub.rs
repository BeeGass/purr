//! Clearance of a dedicated whole-device node.
use serde::{Deserialize, Serialize};

/// A new controller must not schedule protected jobs on an older daemon.
/// Keep the cancellation suffix recognized by the existing controller.
pub const VERSION_SUFFIX: &str = "-scrub.1+cancel.1";

/// A site policy for one node. Jobs cannot supply driver paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Dedicated exclusive partition.
    pub partition: String,
    /// Physical hostname expected on this node.
    pub host: String,
    /// Complete configured GPU inventory, in device order.
    pub files: Vec<String>,
    /// Administrator's erase tool.
    pub program: String,
    /// Independent inventory and readback tool.
    pub verify: String,
    /// Maximum time per invocation.
    pub seconds: u16,
}

fn path(s: &str) -> bool {
    s.starts_with('/')
        && s.len() <= 1024
        && s[1..].split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

impl Policy {
    /// Validate both configuration and recovered records before use.
    #[must_use]
    pub fn valid(&self) -> bool {
        crate::equipment::name(&self.partition)
            && crate::equipment::name(&self.host)
            && path(&self.program)
            && path(&self.verify)
            && self.program != self.verify
            && (1..=30).contains(&self.seconds)
            && (1..=16).contains(&self.files.len())
            && self
                .files
                .iter()
                .enumerate()
                .all(|(i, f)| f.starts_with("/dev/") && path(f) && !self.files[..i].contains(f))
    }

    /// Public views include only the partition and timeout.
    pub fn redact(&mut self) {
        self.host.clear();
        self.program.clear();
        self.verify.clear();
        self.files.clear();
    }
}

/// The site verifier must report the entire immutable device capacity,
/// with no nonzero bytes, surviving contexts or host mappings.
#[must_use]
pub fn cleared(capacity: u64, examined: u64, dirty: u64, clients: u64, mappings: u64) -> bool {
    capacity > 0 && examined == capacity && dirty == 0 && clients == 0 && mappings == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cluster::NodeParams, format};

    #[test]
    fn v4_node_settings_decode_without_a_cleanup_policy() {
        let mut params = NodeParams::default();
        let policy = Policy {
            partition: "reset".into(),
            host: "worker".into(),
            files: vec!["/dev/nvidia0".into()],
            program: "/opt/erase".into(),
            verify: "/opt/readback".into(),
            seconds: 3,
        };
        params.gpu_scrub.insert("n".into(), policy);
        let old = format::reply_as(4, || postcard::to_stdvec(&params).unwrap());
        let restored: NodeParams = format::read_as(4, || postcard::from_bytes(&old).unwrap());
        assert_eq!(restored, NodeParams::default());
        let latest = postcard::to_stdvec(&params).unwrap();
        assert_eq!(postcard::from_bytes::<NodeParams>(&latest).unwrap(), params);
        assert!(VERSION_SUFFIX.ends_with(crate::msg::CANCEL_RELAY));
    }
}
