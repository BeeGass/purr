//! A bounded batch of static node profiles. The worker sees no names.
//! Each module can only intersect a subset already approved by its predecessors.

use super::Packet;
use crate::Value;
use purr_core::plugin::{Hook, MAX_CANDIDATES, Permit};

/// Upper bound including the line ending.
pub const LIMIT: usize = 64 << 10;

/// Separate the fixed request from each varying node. No time, partition,
/// test-only flag or mutable update fields in placement decisions.
pub struct Batch {
    base: Packet,
    nodes: Vec<[i64; 5]>,
}

impl Batch {
    /// Project the immutable part of the request and the current candidates.
    #[must_use]
    pub fn new(mut base: Packet, nodes: &[Permit]) -> Option<Self> {
        if !(1..=MAX_CANDIDATES).contains(&nodes.len()) {
            return None;
        }
        base.0[0] = 4;
        base.0[6] = 0;
        base.0[17] = 0;
        base.0[22..].fill(0);
        let nodes = nodes
            .iter()
            .map(|p| {
                let n = p.profile;
                Some([
                    p.node.0.into(),
                    n.cpus.into(),
                    i64::try_from(n.memory).ok()?,
                    n.gpus.into(),
                    n.weight.into(),
                ])
            })
            .collect::<Option<_>>()?;
        Some(Self { base, nodes })
    }
    /// A single IPC exchange per filter and submission.
    #[must_use]
    pub fn line(&self) -> String {
        let nodes = self
            .nodes
            .iter()
            .map(|row| Value::Arr(row.map(Value::Int).into()))
            .collect();
        crate::question(
            Hook::Filter,
            [
                ("policy_v1", Value::Arr(self.base.0.map(Value::Int).into())),
                ("nodes", Value::Arr(nodes)),
            ],
        )
        .to_string()
    }
    /// Reject partial, expanded and noncanonical inputs.
    #[must_use]
    pub fn read(line: &str) -> Option<Self> {
        fn array<const N: usize>(value: &Value) -> Option<[i64; N]> {
            let items = value.as_array()?;
            if items.len() != N {
                return None;
            }
            let mut words = [0; N];
            for (word, v) in words.iter_mut().zip(items) {
                *word = v.as_int()?;
            }
            Some(words)
        }
        if line.len() >= LIMIT {
            return None;
        }
        let doc = Value::parse(line).ok()?;
        let base = Packet(array(doc.get("policy_v1")?)?);
        let rows = doc.get("nodes")?.as_array()?;
        if base.0[0] != 4 || !(1..=MAX_CANDIDATES).contains(&rows.len()) {
            return None;
        }
        let nodes = rows.iter().map(array).collect::<Option<Vec<[i64; 5]>>>()?;
        let batch = Self { base, nodes };
        (batch.line() == line).then_some(batch)
    }
    /// A fresh instance is run for each candidate. A single error aborts
    /// the whole mask. No prefix can authorize a request.
    ///
    /// # Errors
    ///
    /// Returns the error produced by `run` for the first failing candidate,
    /// aborting evaluation of the remaining candidates.
    pub fn answer<E>(&self, mut run: impl FnMut(Packet) -> Result<bool, E>) -> Result<String, E> {
        let mut mask = String::with_capacity(self.nodes.len());
        for row in &self.nodes {
            let mut p = self.base;
            p.0[24..29].copy_from_slice(row);
            mask.push(if run(p)? { '1' } else { '0' });
        }
        Ok(format!("{{\"message\":\"{mask}\"}}"))
    }
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate/CLI error contract
/// Check the whole reply before modifying anything. The order and identity
/// of the input candidates are fixed by the controller.
///
/// # Errors
///
/// Returns an error if `line` is not a canonical `{"message":"..."}` placement
/// mask of `'0'` and `'1'` characters matching `pool.len()`.
pub fn select(line: &str, pool: &mut Vec<Permit>) -> Result<(), String> {
    let mask = line
        .strip_prefix("{\"message\":\"")
        .and_then(|s| s.strip_suffix("\"}"))
        .ok_or("expected a placement mask")?
        .as_bytes();
    if mask.len() != pool.len() || !mask.iter().all(|&b| matches!(b, b'0' | b'1')) {
        return Err("invalid placement mask".into());
    }
    let mut bits = mask.iter();
    pool.retain(|_| bits.next() == Some(&b'1'));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::ids::NodeIdx;
    use purr_core::plugin::Profile;

    #[test]
    fn complete_masks_only_intersect_and_preserve_profiles() {
        let mut pool: Vec<_> = (0..MAX_CANDIDATES)
            .map(|i| Permit {
                node: NodeIdx(i as u32),
                profile: Profile {
                    cpus: 2,
                    memory: 2048,
                    gpus: 0,
                    weight: 1,
                },
            })
            .collect();
        let batch = Batch::new(Packet([9; 32]), &pool).unwrap();
        let line = batch.line();
        assert!(line.len() < LIMIT);
        assert!(Batch::read(&line.replace("\"nodes\"", "\"env\"")).is_none());
        let keep = Batch::read(&line)
            .unwrap()
            .answer(|packet| {
                assert_eq!(
                    (packet.0[0], packet.0[6], packet.0[17], packet.0[22]),
                    (4, 0, 0, 0)
                );
                Ok::<_, ()>(packet.0[24] % 2 == 0)
            })
            .unwrap();
        let initial = pool.clone();
        for bad in [
            keep.replace('1', "2"),
            keep.replace('1', ""),
            "{}".into(),
            String::new(),
        ] {
            assert!(select(&bad, &mut pool).is_err());
            assert_eq!(pool, initial);
        }
        assert!(
            batch
                .answer(|packet| if packet.0[24] == 3 { Err(()) } else { Ok(true) })
                .is_err()
        );
        select(&keep, &mut pool).unwrap();
        assert_eq!(pool.len(), MAX_CANDIDATES / 2);
        let next = Batch::new(Packet([0; 32]), &pool)
            .unwrap()
            .answer(|p| Ok::<_, ()>(p.0[24] < 5))
            .unwrap();
        select(&next, &mut pool).unwrap();
        assert_eq!(pool, [initial[0], initial[2], initial[4]]);
        assert!(Batch::new(Packet([0; 32]), &vec![initial[0]; MAX_CANDIDATES + 1]).is_none());
    }
}
