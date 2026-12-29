//! Reading a job history as `sacct -P` prints it, for example
//!
//! ```text
//! sacct -a -X -P -S 2026-11-01 -E 2026-12-01 \
//!   -o JobIDRaw,Partition,Submit,Eligible,Start,End,ElapsedRaw,TimelimitRaw,ReqTRES,State
//! ```
//!
//! The columns are found by the names in the header line. `Eligible`, `Start`,
//! `ElapsedRaw` and `TimelimitRaw` are needed, and the request is taken from `ReqTRES`,
//! or from `ReqCPUS`, `ReqMem` and `ReqNodes` without it. `Submit` orders the queue,
//! `End` says when a job that never started was cancelled, `Partition` picks the node
//! group. Times are read as written; with `SLURM_TIME_FORMAT=%s` they are seconds, free
//! of jumps at daylight saving changes.

use std::collections::BTreeMap;

use super::{Job, Workload};

/// Time limit of a job whose limit is not a number of minutes.
pub(crate) const NO_LIMIT: i64 = 30 * 24 * 3600;

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves simulator CLI Result<_, String> contract
/// Reads the output of `sacct -P`. With `columns`, the text has no header line and these
/// names, separated by `|`, say what its columns are.
///
/// # Errors
/// Returns an error if the history is empty, lacks required columns, or yields no readable jobs.
pub fn parse(text: &str, columns: Option<&str>) -> Result<Workload, String> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header = match columns {
        Some(c) => c,
        None => lines.next().ok_or("the history is empty")?,
    };
    let names: Vec<&str> = header.split('|').map(str::trim).collect();
    let column = |name: &str| names.iter().position(|n| n.eq_ignore_ascii_case(name));
    let need = |name: &str| {
        column(name).ok_or_else(|| {
            format!("no column {name}; give the header line or --columns (got {header})")
        })
    };
    let eligible = need("Eligible")?;
    let start = need("Start")?;
    let elapsed = need("ElapsedRaw")?;
    let limit = need("TimelimitRaw")?;
    let tres = column("ReqTRES");
    let cpus = column("ReqCPUS");
    let mem = column("ReqMem");
    let nodes = column("ReqNodes").or_else(|| column("NNodes"));
    if tres.is_none() && cpus.is_none() {
        return Err("no column ReqTRES and no column ReqCPUS".into());
    }
    let submit = column("Submit");
    let end = column("End");
    let partition = column("Partition");
    let state = column("State");
    let id = column("JobIDRaw").or_else(|| column("JobID"));

    let mut workload = Workload::default();
    let mut skipped: BTreeMap<&str, u64> = BTreeMap::new();
    for line in lines {
        let fields: Vec<&str> = line.split('|').collect();
        let get = |i: Option<usize>| i.and_then(|i| fields.get(i)).map_or("", |f| f.trim());
        let Some(eligible) = time(get(Some(eligible))) else {
            *skipped.entry("never eligible").or_insert(0) += 1;
            continue;
        };
        let started = time(get(Some(start)));
        if started.is_none() && get(state).starts_with("PENDING") {
            *skipped.entry("still pending").or_insert(0) += 1;
            continue;
        }
        let limit = get(Some(limit))
            .parse::<i64>()
            .map_or(NO_LIMIT, |m| (m * 60).max(1));
        let ran = get(Some(elapsed)).parse::<i64>().unwrap_or(0);
        let mut request = Request::default();
        if tres.is_some() {
            request.read_tres(get(tres));
        }
        if request.cpus == 0 {
            request.cpus = get(cpus).parse().unwrap_or(1);
            request.nodes = get(nodes).parse().unwrap_or(1);
            request.mem_mb = old_memory(get(mem), request.cpus, request.nodes);
        }
        let n = u64::from(request.nodes.max(1));
        let each = |total: u64| u32::try_from(total.div_ceil(n)).unwrap_or(u32::MAX);
        let started_at = started.map(|s| s.max(eligible));
        let withdrawn = started
            .is_none()
            .then(|| time(get(end)).map_or(eligible, |e| e.max(eligible)));
        let id = match get(id) {
            "" => (workload.jobs.len() + 1).to_string(),
            named => named.to_owned(),
        };
        workload.jobs.push(Job {
            id,
            submitted: time(get(submit)).unwrap_or(eligible),
            eligible,
            nodes: n as u32,
            cpus: each(u64::from(request.cpus)).max(1),
            mem_mb: request.mem_mb.div_ceil(n),
            gpus: each(request.gpus),
            shards: each(request.shards),
            limit,
            runtime: ran.clamp(0, limit),
            capped: ran > limit,
            partition: get(partition).split(',').next().unwrap_or("").to_owned(),
            real_start: started_at,
            withdrawn,
        });
    }
    if workload.jobs.is_empty() {
        return Err(format!("no job could be read; skipped {skipped:?}"));
    }
    workload.skipped = skipped
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    workload.order();
    Ok(workload)
}

/// What one job asks for, in total.
#[derive(Default)]
struct Request {
    cpus: u32,
    nodes: u32,
    mem_mb: u64,
    gpus: u64,
    shards: u64,
}

impl Request {
    /// `billing=8,cpu=8,gres/gpu=1,mem=32G,node=1`
    fn read_tres(&mut self, tres: &str) {
        for item in tres.split(',') {
            let Some((name, value)) = item.split_once('=') else {
                continue;
            };
            match name {
                "cpu" => self.cpus = value.parse().unwrap_or(0),
                "node" => self.nodes = value.parse().unwrap_or(1),
                "mem" => self.mem_mb = memory(value),
                // Typed entries such as gres/gpu:a100 repeat what the plain one says.
                "gres/gpu" => self.gpus = value.parse().unwrap_or(0),
                "gres/shard" => self.shards = value.parse().unwrap_or(0),
                _ => {}
            }
        }
        self.nodes = self.nodes.max(1);
    }
}

/// `24G`, `1536M`, `2.50G` or a number of MB, in MB.
fn memory(text: &str) -> u64 {
    let (number, unit) = match text.find(|c: char| c.is_ascii_alphabetic()) {
        Some(i) => text.split_at(i),
        None => (text, "M"),
    };
    let factor = match unit.chars().next() {
        Some('K' | 'k') => 1.0 / 1024.0,
        Some('G' | 'g') => 1024.0,
        Some('T' | 't') => 1024.0 * 1024.0,
        Some('P' | 'p') => 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    number
        .parse::<f64>()
        .map_or(0, |n| (n * factor).round() as u64)
}

/// `ReqMem` of older versions ends in `n` for each node or `c` for each CPU.
fn old_memory(text: &str, cpus: u32, nodes: u32) -> u64 {
    match text.strip_suffix('c') {
        Some(per_cpu) => memory(per_cpu) * u64::from(cpus),
        None => match text.strip_suffix('n') {
            Some(per_node) => memory(per_node) * u64::from(nodes.max(1)),
            None => memory(text),
        },
    }
}

/// Seconds since the epoch from `2026-12-01T08:30:00` or a plain number.
fn time(text: &str) -> Option<i64> {
    if let Ok(secs) = text.parse::<i64>() {
        return (secs > 0).then_some(secs);
    }
    let (date, clock) = text.split_once('T')?;
    let mut date = date.split('-').map(|p| p.parse::<i64>().ok());
    let mut clock = clock.split(':').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    // Days from the civil calendar, after Howard Hinnant.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    (secs > 0).then_some(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HISTORY: &str = "\
JobIDRaw|Partition|Submit|Eligible|Start|End|ElapsedRaw|TimelimitRaw|ReqTRES|State
12|gpu|2026-01-05T10:00:00|2026-01-05T10:00:05|2026-01-05T10:00:07|2026-01-05T10:00:09|2|60|billing=4,cpu=4,gres/gpu:a100=1,gres/gpu=1,mem=2.50G,node=1|COMPLETED
13|cpu|1767607201|1767607201|Unknown|1767607301|0|UNLIMITED|cpu=64,mem=128000M,node=2|CANCELLED by 1000
14|cpu|2026-01-05T10:00:00|Unknown|Unknown|Unknown|0|60|cpu=1,node=1|PENDING
15|cpu|2026-01-05T09:00:00|2026-01-05T10:00:00|2026-01-05T10:00:00|2026-01-05T10:02:03|123|2|cpu=1,mem=1024M,gres/shard=8,node=1|TIMEOUT
";

    #[test]
    fn a_history_is_read_by_its_column_names() {
        let w = parse(HISTORY, None).unwrap();
        // In the order the queue has them: by submission, then as listed.
        let ids: Vec<(i64, u32, u32, u64, u32, u32)> = w
            .jobs
            .iter()
            .map(|j| (j.limit, j.nodes, j.cpus, j.mem_mb, j.gpus, j.shards))
            .collect();
        assert_eq!(
            ids,
            [
                (120, 1, 1, 1024, 0, 8),
                (3600, 1, 4, 2560, 1, 0),
                (NO_LIMIT, 2, 32, 64_000, 0, 0),
            ]
        );
        assert_eq!(w.jobs[0].runtime, 120, "it ran over its limit");
        assert!(w.jobs[0].capped);
        assert_eq!(w.jobs[1].eligible - w.jobs[1].submitted, 5);
        assert_eq!(w.jobs[1].real_start, Some(w.jobs[1].eligible + 2));
        assert_eq!(w.jobs[2].withdrawn, Some(w.jobs[2].eligible + 100));
        assert_eq!(w.skipped, [("never eligible".to_owned(), 1)]);
    }

    #[test]
    fn old_fields_and_a_missing_header_are_understood() {
        let text = "7|2026-01-05T10:00:00|2026-01-05T10:00:00|10|5|8|1000Mc|2\n";
        let columns = "JobIDRaw|Eligible|Start|ElapsedRaw|TimelimitRaw|ReqCPUS|ReqMem|ReqNodes";
        let w = parse(text, Some(columns)).unwrap();
        let j = &w.jobs[0];
        assert_eq!((j.nodes, j.cpus, j.mem_mb, j.runtime), (2, 4, 4000, 10));
    }

    #[test]
    fn times_are_read_from_the_calendar() {
        assert_eq!(time("1970-01-01T00:00:00"), None, "zero means no time");
        assert_eq!(time("2000-03-01T00:00:00"), Some(951_868_800));
        assert_eq!(time("2026-12-25T23:59:59"), Some(1_798_243_199));
        assert_eq!(time("Unknown"), None);
    }
}
