//! Replay inputs. Only the event driver may inspect `actual` before a job ends.

use std::io::{self, Read};
use std::path::Path;

use purr_sim::rng::Rng;

const YEAR: u64 = 365 * 24 * 3600;
const MAX_JOBS: usize = 100_000;
const MAX_SLOTS: usize = 65_536;
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const HEADER: &str = "submit_s,nodes,limit_s,actual_s,signature,group";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Job {
    pub id: usize,
    pub submit: u64,
    pub nodes: usize,
    pub limit: u64,
    pub actual: u64,
    pub signature: u64,
    pub group: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    Mixed,
    Accurate,
    Burst,
    Drift,
}

// Open interval, including at the two extremes of the generator.
fn unit(rng: &mut Rng) -> f64 {
    ((rng.bits() >> 12) as f64 + 0.5) / (1_u64 << 52) as f64
}

/// The load is useful slot-seconds divided by capacity times arrival span.
/// Rescale only the interarrival gaps, retaining the same jobs across a sweep.
/// A separate stream for arrivals keeps the job mix identical for paired runs.
pub(crate) fn generate(shape: Shape, seed: u64, count: usize, nodes: usize, load: f64) -> Vec<Job> {
    if !(1..=MAX_SLOTS).contains(&nodes)
        || !(1..=MAX_JOBS).contains(&count)
        || !load.is_finite()
        || load <= 0.0
    {
        return Vec::new();
    }
    let mut jobs = Vec::with_capacity(count.min(MAX_JOBS));
    let mut mix = Rng::new(seed);
    let mut arrivals = Rng::new(seed ^ 0xfc94_2201_3c52_a169);
    let mut offsets = Vec::with_capacity(count);
    let mut at = 0.0;
    let mut siblings = 0;
    let mut work = 0_u64;
    for id in 0..count {
        if id != 0 {
            if siblings > 0 {
                siblings -= 1;
            } else {
                at -= libm::log(unit(&mut arrivals));
                if shape == Shape::Burst && arrivals.percent(30) {
                    siblings = 7 + arrivals.below(17);
                }
            }
        }
        offsets.push(at);

        // A family has a characteristic width and duration. The request is
        // determined before drawing runtime noise. A drift keeps its signature.
        let family = mix.weighted(&[30, 22, 17, 13, 10, 6, 2]);
        let (width, base) = [
            (1, 90.0),
            (2, 240.0),
            (4, 450.0),
            (nodes / 8, 900.0),
            (nodes / 4, 1350.0),
            (nodes / 2, 480.0),
            (nodes, 960.0),
        ][family];
        let group = mix.below(4) as usize;
        let width = width.clamp(1, nodes);
        let requested = 60 * (base * (3.0 + 5.0 * unit(&mut mix)) / 60.0).ceil() as u64;
        let normal = libm::sqrt(-2.0 * libm::log(unit(&mut mix)))
            * libm::cos(std::f64::consts::TAU * unit(&mut mix));
        let drift = if shape == Shape::Drift && id >= count / 2 {
            if family.is_multiple_of(2) { 1.8 } else { 0.6 }
        } else {
            1.0
        };
        let actual = (base * drift * libm::exp(0.35 * normal).clamp(0.3, 1.6)).round() as u64;
        jobs.push(Job {
            id,
            submit: 0,
            nodes: width,
            limit: if shape == Shape::Accurate {
                actual
            } else {
                requested
            },
            actual,
            signature: (family * 4 + group) as u64,
            group,
        });
        work += width as u64 * actual;
    }
    if count > 1 {
        let span = work as f64 / (nodes as f64 * load);
        if !span.is_finite() || span > YEAR as f64 || span < 0.5 {
            return Vec::new();
        }
        for (job, offset) in jobs.iter_mut().zip(offsets) {
            job.submit = (offset / at * span).round() as u64;
        }
    }
    jobs
}

/// Read a numeric, already sanitized trace in arrival order. Reject impossible
/// rows rather than clipping durations or silently discarding difficult jobs.
pub(crate) fn load(path: &Path, nodes: usize) -> io::Result<Vec<Job>> {
    let meta = path.metadata()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(invalid("expected a regular CSV file of at most 8 MiB"));
    }
    let mut source = String::new();
    std::fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut source)?;
    if source.len() as u64 > MAX_BYTES {
        return Err(invalid("trace exceeds 8 MiB"));
    }
    parse(&source, nodes)
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn parse(source: &str, nodes: usize) -> io::Result<Vec<Job>> {
    let mut lines = source.lines();
    if lines.next() != Some(HEADER) {
        return Err(invalid(format!("expected {HEADER}")));
    }
    if !(1..=MAX_SLOTS).contains(&nodes) {
        return Err(invalid("invalid trace capacity"));
    }
    let mut jobs = Vec::new();
    let mut previous = 0;
    let mut reserved = 0_u64;
    for (id, line) in lines.enumerate() {
        let bad = || invalid(format!("invalid numeric trace row {}", id + 2));
        if id >= MAX_JOBS {
            return Err(invalid("trace exceeds 100,000 jobs"));
        }
        let mut fields = line.split(',');
        let mut number = || {
            fields
                .next()
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(bad)
        };
        let submit = number()?;
        let width = number()?;
        let limit = number()?;
        let actual = number()?;
        let signature = number()?;
        let group = number()?;
        if fields.next().is_some()
            || (id == 0 && submit != 0)
            || submit < previous
            || submit > YEAR
            || !(1..=nodes as u64).contains(&width)
            || !(1..=YEAR).contains(&limit)
            || !(1..=limit).contains(&actual)
            || group >= 4
        {
            return Err(bad());
        }
        // Check the worst-case aggregate in slot-milliseconds before replay.
        reserved = reserved.checked_add(width * limit * 1000).ok_or_else(bad)?;
        jobs.push(Job {
            id,
            submit,
            nodes: width as usize,
            limit,
            actual,
            signature,
            group: group as usize,
        });
        previous = submit;
    }
    if jobs.is_empty() {
        return Err(invalid("empty trace"));
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweeps_retain_the_identical_work_and_realize_the_target_load() {
        let reference = generate(Shape::Mixed, 42, 1000, 64, 0.7);
        assert_eq!(reference, generate(Shape::Mixed, 42, 1000, 64, 0.7));
        assert!(reference.iter().any(|j| j.nodes == 1));
        assert!(reference.iter().any(|j| j.nodes == 64));
        for shape in [Shape::Mixed, Shape::Burst, Shape::Accurate, Shape::Drift] {
            for load in [0.5, 0.9, 1.15] {
                let jobs = generate(shape, 42, 1000, 64, load);
                assert_eq!(jobs.len(), reference.len());
                let mut work = 0;
                for (j, original) in jobs.iter().zip(&reference) {
                    assert_eq!((j.nodes, j.signature), (original.nodes, original.signature));
                    assert!(j.limit >= j.actual && j.actual > 0);
                    if shape == Shape::Accurate {
                        assert_eq!(j.actual, j.limit);
                    } else {
                        assert_eq!(j.limit, original.limit);
                    }
                    if shape == Shape::Drift && j.id >= 500 {
                        assert_ne!(j.actual, original.actual);
                    } else {
                        assert_eq!(j.actual, original.actual);
                    }
                    work += j.nodes as u64 * j.actual;
                }
                assert!(jobs.windows(2).all(|p| p[0].submit <= p[1].submit));
                let observed = work as f64 / (64 * jobs[999].submit) as f64;
                assert!((load - observed).abs() < 0.0001);
                if shape == Shape::Burst {
                    assert!(jobs.windows(8).any(|p| p[0].submit == p[7].submit));
                }
            }
        }
    }

    #[test]
    fn numeric_trace_rejects_missing_invalid_or_out_of_order_rows() -> io::Result<()> {
        let good = format!("{HEADER}\n0,2,300,30,8,0\n");
        let jobs = parse(&(good.clone() + "0,1,3600,8,10,3\n"), 2)?;
        assert_eq!(jobs[1].id, 1);
        for row in [
            "5,3,100,3,2,0",
            "1,1,3,4,2,0",
            "3,1,3,0,2,0",
            "0,1,31536001,2,2,0",
            "0,1,10,5,jobname,0",
            "0,1,10,5,2,4",
            "0,1,10,5,2,0,9",
            "0,1,10,5,2",
            "0,1,10,5,2,0\n2,1,10,5,2,0\n1,1,10,5,2,0",
            "18446744073709551616,1,10,5,2,0",
        ] {
            assert!(parse(&(good.clone() + row), 2).is_err());
        }
        assert!(parse(HEADER, 2).is_err());
        assert!(parse(&good, 0).is_err());
        assert!(generate(Shape::Mixed, 0, 1, 0, 1.0).is_empty());
        assert!(generate(Shape::Mixed, 0, 1, 32, f64::NAN).is_empty());
        Ok(())
    }
}
