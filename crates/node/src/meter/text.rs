//! The text that a meter writes: how a sample is put into lines, and how samples and
//! descriptions are read from what may be anything.

use std::fmt::Write as _;
use std::path::Path;

use super::{Described, LINE, MOST_MHZ, MeterCard, MeterSample, MeterUse, SliceOf};

/// Most GPUs a description is believed to name.
const GPUS: usize = 1024;
/// Most lines of one sample, more than any node has processes on its GPUs.
const LINES: usize = 16 * 1024;
/// Most memory a line is believed to name, in MiB, so that sums of figures cannot overflow.
const MOST_MB: u64 = 1 << 32;

impl MeterSample {
    /// Appends the lines that say this.
    pub(super) fn write(&self, out: &mut String) {
        let figure = |out: &mut String, name: &str, n: u64| {
            if n > 0 {
                let _ = write!(out, " {name} {n}");
            }
        };
        for c in &self.cards {
            let _ = write!(out, "gpu {}", c.file.display());
            figure(out, "memory", c.mem_mb);
            figure(out, "used", c.used_mb);
            if let Some(busy) = c.busy {
                let _ = write!(out, " busy {busy}");
            }
            figure(out, "temp", c.temp.into());
            figure(out, "clock", c.clock.into());
            if let Some(mj) = c.energy_mj {
                let _ = write!(out, " energy_mj {mj}");
            }
            for (word, said) in [(" slowed", c.slowed), (" blind", c.blind)] {
                if said {
                    out.push_str(word);
                }
            }
            out.push('\n');
        }
        for u in &self.uses {
            let _ = write!(out, "use {} pid {}", u.file.display(), u.pid);
            figure(out, "used", u.used_mb);
            if let Some(busy) = u.busy {
                let _ = write!(out, " busy {busy}");
            }
            for (key, value) in [
                ("sm", u.sm),
                ("hbm", u.memory),
                ("tensor", u.tensor),
                ("pcie", u.pcie),
                ("nvlink", u.nvlink),
            ] {
                if let Some(value) = value {
                    let _ = write!(out, " {key} {value}");
                }
            }
            out.push('\n');
        }
        out.push_str("end\n");
    }
}

/// One line of a meter.
enum Line {
    Card(MeterCard),
    Use(MeterUse),
    End,
}

/// A number, cut off at `most`; nothing if the word is none.
fn number(word: Option<&str>, most: u64) -> Option<u64> {
    Some(word?.parse::<u64>().ok()?.min(most))
}

/// Reads one line. Words and lines that are not known are skipped, so that a later version
/// may say more.
fn parse(line: &str) -> Option<Line> {
    let mut words = line.split_ascii_whitespace();
    match words.next()? {
        "end" => Some(Line::End),
        "gpu" => {
            let mut card = MeterCard {
                file: words.next()?.into(),
                ..MeterCard::default()
            };
            while let Some(word) = words.next() {
                match word {
                    "memory" => card.mem_mb = number(words.next(), MOST_MB).unwrap_or(0),
                    "used" => card.used_mb = number(words.next(), MOST_MB).unwrap_or(0),
                    "busy" => card.busy = number(words.next(), 100).map(|n| n as u8),
                    "temp" => card.temp = number(words.next(), 255).unwrap_or(0) as u8,
                    "clock" => card.clock = number(words.next(), MOST_MHZ).unwrap_or(0) as u32,
                    "energy_mj" => card.energy_mj = number(words.next(), u64::MAX),
                    "slowed" => card.slowed = true,
                    "blind" => card.blind = true,
                    _ => {}
                }
            }
            Some(Line::Card(card))
        }
        "use" => {
            let percent = |word: Option<&str>| word?.parse::<u8>().ok().filter(|&n| n <= 100);
            let mut found = MeterUse {
                file: words.next()?.into(),
                ..MeterUse::default()
            };
            while let Some(word) = words.next() {
                match word {
                    "pid" => found.pid = words.next().and_then(|w| w.parse().ok()).unwrap_or(0),
                    "used" => found.used_mb = number(words.next(), MOST_MB).unwrap_or(0),
                    "busy" => found.busy = number(words.next(), 100).map(|n| n as u8),
                    "sm" => found.sm = percent(words.next()),
                    "hbm" => found.memory = percent(words.next()),
                    "tensor" => found.tensor = percent(words.next()),
                    "pcie" => found.pcie = percent(words.next()),
                    "nvlink" => found.nvlink = percent(words.next()),
                    _ => {}
                }
            }
            // Without a process it says nothing about anybody.
            (found.pid > 0).then_some(Line::Use(found))
        }
        _ => None,
    }
}

/// Puts samples together from what a meter writes, however it arrives.
#[derive(Debug, Default)]
pub(super) struct Parser {
    pub(super) line: Vec<u8>,
    /// The line at hand is too long and is skipped.
    overlong: bool,
    sample: MeterSample,
    /// The sample at hand has too many lines to be believed.
    overfull: bool,
}

impl Parser {
    /// Takes in bytes and calls `done` with every sample that they complete.
    pub(super) fn feed(&mut self, bytes: &[u8], done: &mut impl FnMut(MeterSample)) {
        for &byte in bytes {
            if byte != b'\n' {
                self.overlong |= self.line.len() >= LINE;
                if !self.overlong {
                    self.line.push(byte);
                }
                continue;
            }
            let line = if std::mem::take(&mut self.overlong) {
                None
            } else {
                parse(&String::from_utf8_lossy(&self.line))
            };
            self.line.clear();
            match line {
                Some(Line::End) => {
                    let sample = std::mem::take(&mut self.sample);
                    if !std::mem::take(&mut self.overfull) {
                        done(sample);
                    }
                }
                Some(Line::Card(card)) => {
                    if let Some(sample) = self.room() {
                        sample.cards.push(card);
                    }
                }
                Some(Line::Use(found)) => {
                    if let Some(sample) = self.room() {
                        sample.uses.push(found);
                    }
                }
                None => {}
            }
        }
    }

    /// The sample at hand, while it has room for another line.
    fn room(&mut self) -> Option<&mut MeterSample> {
        self.overfull |= self.sample.cards.len() + self.sample.uses.len() >= LINES;
        (!self.overfull).then_some(&mut self.sample)
    }
}

/// Reads a description. A line counts only if it arrived completely.
pub(super) fn descriptions(text: &str) -> Vec<Described> {
    let mut found: Vec<Described> = Vec::new();
    let lines = text
        .split_inclusive('\n')
        .filter_map(|l| l.strip_suffix('\n'));
    for line in lines.filter(|l| l.len() <= LINE) {
        let mut words = line.split_ascii_whitespace();
        let (Some(kind @ ("gpu" | "model" | "nvlink" | "slice")), Some(file)) =
            (words.next(), words.next())
        else {
            continue;
        };
        let file = Path::new(file);
        let at = found.iter().position(|d| d.file == file);
        // No node has so many GPUs, and looking through them all must stay cheap.
        if at.is_none() && found.len() >= GPUS {
            continue;
        }
        let at = at.unwrap_or_else(|| {
            found.push(Described {
                file: file.to_owned(),
                ..Described::default()
            });
            found.len() - 1
        });
        let gpu = &mut found[at];
        match kind {
            "gpu" => {
                while let Some(word) = words.next() {
                    match word {
                        "memory" => gpu.mem_mb = number(words.next(), MOST_MB).unwrap_or(0),
                        "pci" => words.next().unwrap_or_default().clone_into(&mut gpu.pci),
                        _ => {}
                    }
                }
            }
            "slice" => {
                let mut of = SliceOf::default();
                while let Some(word) = words.next() {
                    match word {
                        "card" => of.card = words.next().unwrap_or_default().into(),
                        "instance" => of.instance = words.next().unwrap_or_default().into(),
                        "uuid" => words.next().unwrap_or_default().clone_into(&mut of.uuid),
                        "memory" => gpu.mem_mb = number(words.next(), MOST_MB).unwrap_or(0),
                        _ => {}
                    }
                }
                let complete = !of.card.as_os_str().is_empty()
                    && !of.instance.as_os_str().is_empty()
                    && !of.uuid.is_empty();
                gpu.slice = complete.then_some(of);
            }
            "model" => gpu.model = words.collect::<Vec<_>>().join(" "),
            "nvlink" => {
                if let (Some(peer), Some(n)) = (words.next(), number(words.next(), 255)) {
                    gpu.nvlinks.push((peer.into(), n as u8));
                }
            }
            _ => {}
        }
    }
    found
}

#[cfg(test)]
mod tests;
