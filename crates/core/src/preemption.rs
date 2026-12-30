//! Selecting victims from the ordered list of eligible jobs.
//! The predicate must be deterministic and test placement without side effects.

/// Maximum candidate count considered by the greedy irreducibility pass.
pub const MAX_CANDIDATES: usize = 256;

/// Small sets are searched in increasing cardinality. For a larger set, remove
/// dispensable victims in reverse preference order and re-check every survivor.
/// The last check matters for non-monotone placement heuristics. More than
/// [`MAX_CANDIDATES`] candidates or an inconclusive trial leaves all jobs in place.
#[must_use]
pub fn select(n: usize, mut fits: impl FnMut(&[usize]) -> bool) -> Vec<usize> {
    let mut picked = Vec::new();
    if n == 0 || n > MAX_CANDIDATES || fits(&[]) {
        return picked;
    }
    if n <= 7 {
        for count in 1..=n {
            for mask in 1..(1_usize << n) {
                if mask.count_ones() as usize == count {
                    picked.clear();
                    picked.extend((0..n).filter(|i| mask & (1 << i) != 0));
                    if fits(&picked) {
                        return picked;
                    }
                }
            }
        }
        return Vec::new();
    }
    picked.extend(0..n);
    if !fits(&picked) {
        return Vec::new();
    }
    for i in (0..n).rev() {
        let value = picked.remove(i);
        if !fits(&picked) {
            picked.insert(i, value);
        }
    }
    for i in 0..picked.len() {
        let mut fewer = picked.clone();
        fewer.remove(i);
        if fits(&fewer) {
            return Vec::new();
        }
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::{MAX_CANDIDATES, select};

    #[test]
    fn a_large_set_is_irreducible_or_refused() {
        for n in 8..=64 {
            let need = n / 2;
            let picked = select(n, |set| set.len() >= need);
            assert_eq!(picked, (0..need).collect::<Vec<_>>());
        }
        for n in [65_usize, 128, MAX_CANDIDATES] {
            let need = n / 3;
            let picked = select(n, |set| set.len() >= need);
            assert_eq!(picked, (0..need).collect::<Vec<_>>());
        }
        assert_eq!(select(MAX_CANDIDATES + 1, |_| true), []);
        // Non-monotone placement above 64 candidates is still refused.
        let picked = select(80, |s| {
            s.len() == 80 || !s.contains(&0) && (s.len() == 79 || !s.contains(&2) && s.len() == 78)
        });
        assert_eq!(picked, []);
        // Removing 2 becomes possible only after removing 0. The final pass
        // detects this non-monotone placement result and refuses the plan.
        let picked = select(8, |s| {
            s.len() == 8 || !s.contains(&0) && (s.len() == 7 || !s.contains(&2) && s.len() == 6)
        });
        assert_eq!(picked, []);
    }
}
