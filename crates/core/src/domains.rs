//! Hard, independent limits on distinct locations in a grant. A node is
//! eligible only when it has exactly one label for each requested layer.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// An upper bound on the number of values used in one layer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Bound {
    /// First component after domain. in a node feature.
    pub layer: String,
    /// Inclusive maximum number of distinct groups.
    pub max: u32,
}

fn part(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Accept up to eight independently named layers.
#[must_use]
pub fn valid(bounds: &[Bound]) -> bool {
    let mut seen = BTreeSet::new();
    bounds.len() <= 8
        && bounds
            .iter()
            .all(|b| part(&b.layer) && b.max > 0 && seen.insert(&b.layer))
}

/// Parse --domains=nvlink:1,leaf:2,rack:1.
#[must_use]
pub fn parse(text: &str) -> Option<Vec<Bound>> {
    let items: Vec<Bound> = text
        .split(',')
        .take(9)
        .map(|s| {
            let (layer, maximum) = s.split_once(':')?;
            Some(Bound {
                layer: layer.to_owned(),
                max: maximum.parse().ok()?,
            })
        })
        .collect::<Option<_>>()?;
    valid(&items).then_some(items)
}

impl Bound {
    /// A missing or ambiguous membership cannot satisfy a hard constraint.
    #[must_use]
    pub fn location<'a>(&self, features: &'a [String]) -> Option<&'a str> {
        let mut matches = features.iter().filter_map(|s| {
            let (layer, value) = s.strip_prefix("domain.")?.split_once('.')?;
            (layer == self.layer).then_some(value)
        });
        let value = matches.next()?;
        (part(value) && matches.next().is_none()).then_some(value)
    }
}

/// Number of groups in a maximal search alternative. Every admissible
/// smaller subset can be extended to one of these supersets.
#[must_use]
pub fn width(groups: usize, maximum: u32) -> usize {
    groups.min(maximum as usize)
}
