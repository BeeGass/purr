//! Task bindings as written by a client and read again, independently, by a node.
//!
//! These travel as environment strings. A list is indexed by rank *on this node*.

/// A list of sets, one per local rank. Counts are cumulative so that a repetition
/// never makes copies of a large mask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct List {
    entries: Vec<(u32, Vec<usize>)>,
    len: u32,
}

impl List {
    /// Read decimal or 0x-prefixed IDs (map) or hexadecimal bit sets (mask).
    ///
    /// # Errors
    /// Returns the offending item if the list syntax, repeat count, digit
    /// range, mask width, or aggregate element limit is invalid.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &str> contract
    pub fn parse(list: &str, mask: bool) -> Result<Self, &str> {
        // No kernel CPU, NUMA node or configured device number is this large.
        const LIMIT: usize = 1 << 16;
        let mut entries = Vec::new();
        let mut len = 0_u32;
        // Bound aggregate storage as well as a single mask. Clients may
        // supply environment strings directly over the step socket.
        let mut remaining = 1 << 20;
        for item in list.split(',') {
            let (text, repeat) = item.split_once('*').unwrap_or((item, "1"));
            if !repeat.bytes().all(|b| b.is_ascii_digit()) || entries.len() == LIMIT {
                return Err(item);
            }
            let count = repeat.parse::<u32>().ok().filter(|&n| n > 0).ok_or(item)?;
            len = len.checked_add(count).ok_or(item)?;
            let hex = text.strip_prefix("0x");
            let digits = hex.unwrap_or(text);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(item);
            }
            let values = if mask {
                if digits.len() > LIMIT / 4 {
                    return Err(item);
                }
                let mut bits = Vec::new();
                for (place, digit) in digits.chars().rev().enumerate() {
                    let value = digit.to_digit(16).ok_or(item)?;
                    bits.extend(
                        (0..4)
                            .filter(|b| value >> b & 1 != 0)
                            .map(|b| place * 4 + b),
                    );
                }
                if bits.is_empty() {
                    return Err(item);
                }
                bits
            } else {
                let radix = if hex.is_some() { 16 } else { 10 };
                let id = usize::from_str_radix(digits, radix).map_err(|_| item)?;
                if id >= LIMIT {
                    return Err(item);
                }
                vec![id]
            };
            if values.len() > remaining {
                return Err(item);
            }
            remaining -= values.len();
            entries.push((len, values));
        }
        Ok(Self { entries, len })
    }

    /// Reuse the list from its beginning if it is shorter than the number of tasks.
    #[must_use]
    pub fn at(&self, rank: u32) -> &[usize] {
        let offset = rank % self.len;
        &self.entries[self.entries.partition_point(|(end, _)| *end <= offset)].1
    }
}

/// Which GPUs are visible to each task, within the step's allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gpu {
    /// All GPUs of this step.
    None,
    /// All GPUs next to the task's CPUs.
    Closest,
    /// Consecutive groups of this many tasks share one GPU.
    Single(u32),
    /// Give each task this many GPUs, preferring local devices.
    PerTask(u32),
    /// IDs or masks specified explicitly.
    Listed(List),
}

impl Gpu {
    /// A GPU binding, without the `gres/gpu:` prefix, and whether to report it.
    #[must_use]
    pub fn parse(value: &str) -> Option<(Self, bool)> {
        let verbose = value.strip_prefix("verbose,");
        let count = |n: &str| n.parse::<u32>().ok().filter(|&n| n > 0);
        let kind = match verbose.unwrap_or(value) {
            "none" => Self::None,
            "closest" => Self::Closest,
            other => match other.split_once(':')? {
                ("single", n) => Self::Single(count(n)?),
                ("per_task", n) => Self::PerTask(count(n)?),
                ("map" | "map_gpu", list) => Self::Listed(List::parse(list, false).ok()?),
                ("mask" | "mask_gpu", list) => Self::Listed(List::parse(list, true).ok()?),
                _ => return None,
            },
        };
        Some((kind, verbose.is_some()))
    }
}

/// Memory placement selected by `--mem-bind`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    /// How to choose the nodes.
    pub kind: MemoryKind,
    /// Allow fallback from the first selected node.
    pub prefer: bool,
    /// Report the placement on standard error.
    pub verbose: bool,
}

/// How a task selects NUMA memory nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MemoryKind {
    /// Leave the task's memory policy alone.
    #[default]
    None,
    /// Allocate near the CPU that first touches the page.
    Local,
    /// Cycle over the permitted nodes.
    Rank,
    /// IDs or masks specified explicitly.
    Listed(List),
}

impl Memory {
    /// Read a memory policy and its modifiers. A list consumes all remaining items.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let mut binding = Self::default();
        let mut rest = value;
        loop {
            for (prefix, mask) in [("map_mem:", false), ("mask_mem:", true)] {
                if let Some(list) = rest.strip_prefix(prefix) {
                    binding.kind = MemoryKind::Listed(List::parse(list, mask).ok()?);
                    return Some(binding);
                }
            }
            let (word, after) = rest
                .split_once(',')
                .map_or((rest, None), |(w, a)| (w, Some(a)));
            match word {
                "v" | "verbose" => binding.verbose = true,
                "q" | "quiet" => binding.verbose = false,
                "p" | "prefer" => binding.prefer = true,
                "no" | "none" => binding.kind = MemoryKind::None,
                "local" => binding.kind = MemoryKind::Local,
                "rank" => binding.kind = MemoryKind::Rank,
                "nosort" => {}
                _ => return None,
            }
            let Some(tail) = after else {
                return Some(binding);
            };
            rest = tail;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_cycle_by_local_rank_and_keep_large_repetitions_compact() {
        let list = List::parse("0x3*2,100000000000000000", true).unwrap();
        assert_eq!(list.at(1), [0, 1]);
        assert_eq!(list.at(2), [68]);
        assert_eq!(list.at(3), [0, 1]);
        let map = List::parse("0xc*4294967295", false).unwrap();
        assert_eq!(map.entries.len(), 1);
        assert_eq!(map.at(0xffff_fff0), [12]);
        for bad in [
            "",
            ",",
            "1*0",
            "1*-1",
            "1*4294967295,2",
            "0x",
            "65536",
            "ff",
        ] {
            assert!(List::parse(bad, false).is_err(), "{bad}");
        }
        assert!(List::parse("0", true).is_err());
        assert!(List::parse(&"1".repeat(16385), true).is_err());
    }

    #[test]
    fn malformed_or_empty_bindings_fail_before_placement() {
        for bad in ["single:0", "per_task:0", "mask:0", "map:0*0", "verbose,"] {
            assert_eq!(Gpu::parse(bad), None);
        }
        for bad in ["", "map_mem:", "rank,", "mask_mem:0", "map_mem:1*0"] {
            assert_eq!(Memory::parse(bad), None);
        }
        let m = Memory::parse("verbose,prefer,mask_mem:0x3*2,4").unwrap();
        assert!(m.verbose && m.prefer);
        assert_eq!(
            m.kind,
            MemoryKind::Listed(List::parse("3*2,4", true).unwrap())
        );
    }
}
