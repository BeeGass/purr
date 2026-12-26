//! Lines in a log that others can cause as often as they like.

use std::time::{Duration, Instant};

/// How many lines are written in a while; the rest are counted.
const LINES: u32 = 10;
const WHILE: Duration = Duration::from_secs(10);

/// What anyone on the machine or the network can cause at will is said only so often: a log
/// that a stranger can fill hides what matters, and fills the disk.
#[derive(Debug, Default)]
pub struct Sparing {
    since: Option<Instant>,
    said: u32,
    unsaid: u64,
}

impl Sparing {
    /// Whether to write one more line now. If so, also how many were left out before it.
    pub fn more(&mut self, now: Instant) -> Option<u64> {
        if self
            .since
            .is_none_or(|since| now.duration_since(since) >= WHILE)
        {
            (self.since, self.said) = (Some(now), 0);
        }
        if self.said == LINES {
            self.unsaid += 1;
            return None;
        }
        self.said += 1;
        Some(std::mem::take(&mut self.unsaid))
    }

    /// Passes `line` on to `log`, unless enough has been said for now. The first line after
    /// some were left out says how many.
    pub fn say(&mut self, line: String, log: impl Fn(String)) {
        if let Some(unsaid) = self.more(Instant::now()) {
            if unsaid > 0 {
                log(format!("{unsaid} lines like the next one were left out"));
            }
            log(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_while_has_room_for_so_many_lines_and_the_rest_are_counted() {
        let start = Instant::now();
        let mut sparing = Sparing::default();
        let said = (0..100).filter(|_| sparing.more(start).is_some()).count();
        assert_eq!(said, 10);
        let short = WHILE.saturating_sub(Duration::from_millis(1));
        assert_eq!(sparing.more(start + short), None);
        assert_eq!(sparing.more(start + WHILE), Some(91));
        assert_eq!(sparing.more(start + WHILE), Some(0));
    }
}
