//! A memory attachment has a per-node cost, unlike a job-wide storage or
//! power budget. Placement and the resource calendar must agree on width.
use std::borrow::Cow;
use std::sync::Arc;

use crate::cluster::Params;
use crate::equipment::attachment;
use crate::ids::{NodeIdx, PartIdx};
use crate::time::Time;

use super::shape::Shape;
use super::{Impossible, Scheduler};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Charge {
    pub index: u16,
    pub each: u32,
}

#[derive(Clone, Debug)]
pub(super) struct Binding {
    part: PartIdx,
    profile: String,
    default: bool,
    charge: Charge,
    members: Arc<[NodeIdx]>,
    limit: u32,
    fenced: bool,
}

impl Scheduler {
    pub(super) fn configure_memory(&mut self, params: &Params) {
        self.memory.clear();
        for pool in &params.node.memory_pools {
            let members: Arc<[NodeIdx]> = self
                .parts
                .iter()
                .flatten()
                .filter(|p| pool.profiles.iter().any(|(part, _)| part == &p.cfg.name))
                .flat_map(|p| p.nodes.iter().copied())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            for p in params.node.hardware.iter().filter(|p| pool.contains(p)) {
                let Some(i) = self
                    .parts
                    .iter()
                    .position(|part| part.as_ref().is_some_and(|a| a.cfg.name == p.partition))
                else {
                    continue;
                };
                self.memory.push(Binding {
                    part: PartIdx(i as u16),
                    profile: p.name.clone(),
                    default: p.default,
                    charge: Charge {
                        // The parser limits all pool indices to less than u16::MAX.
                        index: self.pool.position(&pool.key()).unwrap_or(u16::MAX),
                        each: p.attach_mib.unwrap_or(0),
                    },
                    members: Arc::clone(&members),
                    limit: pool.capacity_mib,
                    fenced: false,
                });
            }
        }
    }

    pub(super) fn attachment(
        &self,
        part: PartIdx,
        profile: Option<&str>,
        min: u32,
        max: &mut u32,
    ) -> Result<Option<Charge>, Impossible> {
        let Some(binding) = self
            .memory
            .iter()
            .find(|m| m.part == part && profile.map_or(m.default, |name| name == m.profile))
        else {
            return Ok(None);
        };
        let charge = binding.charge;
        if !self.select_memory
            || charge.index == u16::MAX
            || attachment(charge.each, min, binding.limit).is_none()
        {
            return Err(Impossible::License(
                "the memory fabric cannot supply this allocation".into(),
            ));
        }
        *max = (*max).min(binding.limit / charge.each);
        Ok(Some(charge))
    }

    pub(crate) fn memory_barriers(&mut self, state: &crate::state::State) {
        let mut changed = false;
        let unknown = state
            .backing
            .values()
            .filter(|h| h.returning)
            .filter_map(|h| self.pool.position(&h.key))
            .collect::<std::collections::BTreeSet<_>>();
        for m in &mut self.memory {
            let fenced = unknown.contains(&m.charge.index);
            changed |= m.fenced != fenced;
            m.fenced = fenced;
        }
        if changed {
            self.reconsider();
        }
    }

    /// A controller losing contact with a member cannot know whether that
    /// host still has memory attached. Do not lend those bytes elsewhere.
    pub(super) fn connected(&self, memory: Charge) -> bool {
        self.memory
            .iter()
            .find(|m| m.charge.index == memory.index)
            .is_some_and(|m| {
                !m.fenced
                    && !m.members.is_empty()
                    && m.members.iter().all(|n| self.nodes[n.idx()].usable)
            })
    }

    /// Only the maximum width is negotiable. Keep every required node,
    /// task, floor, constraint and software licence in the narrower search.
    pub(super) fn bounded_width<'a>(
        &self,
        shape: &'a Shape,
        at: Time,
        until: Time,
    ) -> Option<Cow<'a, Shape>> {
        let Some(charge) = shape.memory else {
            return Some(Cow::Borrowed(shape));
        };
        if !self.connected(charge) {
            return None;
        }
        let width = self.pool.available_mib(charge.index, at, until) / charge.each;
        if width < shape.min_nodes || width.saturating_mul(shape.node_tasks) < shape.tasks {
            return None;
        }
        if width >= shape.max_nodes {
            return Some(Cow::Borrowed(shape));
        }
        let mut limited = shape.clone();
        limited.limit_width(width);
        Some(Cow::Owned(limited))
    }
}

impl Shape {
    fn limit_width(&mut self, width: u32) {
        self.max_nodes = self.max_nodes.min(width);
        // The old example may have required extra nodes.
        self.example.0 = None;
        if let Some(want) = &mut self.preferred {
            if want.min_nodes > width {
                self.preferred = None;
            } else {
                Arc::make_mut(want).limit_width(width);
            }
        }
    }

    pub(super) fn attached(&self) -> u32 {
        self.memory.map_or(0, |m| m.each)
    }

    /// Substitute the exact attachment for the template's minimum. All
    /// alternatives carry the pool claim, even for a software licence OR.
    pub(super) fn charges(
        &self,
        alternative: usize,
        nodes: usize,
    ) -> Option<Cow<'_, [(u16, u32)]>> {
        let list = self.license_list(alternative);
        let Some(charge) = self.memory else {
            return Some(Cow::Borrowed(list));
        };
        let width = u32::try_from(nodes).ok()?;
        if width < self.min_nodes || width > self.max_nodes {
            return None;
        }
        let mut exact = list.to_vec();
        let item = exact.iter_mut().find(|c| c.0 == charge.index)?;
        item.1 = attachment(charge.each, width, u32::MAX)?;
        Some(Cow::Owned(exact))
    }
}
