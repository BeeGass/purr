//! sprio: what the priorities of waiting jobs are made of.

use std::cmp::Ordering;
use std::fmt::Write;

use purr_core::view::accounting::{PrioritiesView, PriorityRow};
use purr_core::view::{Answer, Query};

use crate::args::{Args, items, uid};
use crate::facts::People;
use crate::table::Layout;
use crate::{Stop, multi};

const OPTIONS: &str = "jobs?j long:l cluster=M clusters= noheader:h norm:n partition=p format=o \
    sort=S user=u users= weights:w verbose:v version:V federation: local: sibling: help: usage:";

const HELP: &str = "\
Usage: sprio [OPTIONS]
  -j, --jobs[=list]        only these jobs
  -l, --long               more columns
  -M, --clusters=name      the cluster to ask
  -h, --noheader           no header line
  -n, --norm               factors between zero and one
  -p, --partition=list     only these partitions
  -o, --format=format      the columns, as squeue takes them
  -S, --sort=list          sort by these columns, `-` for descending
  -u, --user=list          only the jobs of these users
  -w, --weights            the weights of the factors
  -V, --version            the version
      --help               this text
";

/// The header of a column letter.
fn header(letter: char) -> Option<&'static str> {
    Some(match letter {
        'i' => "JOBID",
        'r' | 'P' | 'p' => "PARTITION",
        'Y' | 'y' => "PRIORITY",
        'S' => "SITE",
        'A' | 'a' => "AGE",
        'B' | 'b' => "ASSOC",
        'F' | 'f' => "FAIRSHARE",
        'J' | 'j' => "JOBSIZE",
        'Q' | 'q' => "QOS",
        'n' => "QOSNAME",
        'N' => "NICE",
        'u' => "USER",
        'o' => "ACCOUNT",
        'c' => "CLUSTER",
        'T' | 't' => "TRES",
        _ => return None,
    })
}

/// The factor and weight of a column letter.
fn factor(view: &PrioritiesView, row: &PriorityRow, letter: char) -> Option<(i64, u32)> {
    let f = &row.factors;
    let w = &view.weights;
    Some(match letter.to_ascii_lowercase() {
        'a' => (f.age, w.age),
        'b' => (f.assoc, w.assoc),
        'f' => (f.fair_share, w.fairshare),
        'j' => (f.job_size, w.job_size),
        'p' => (f.partition, w.partition),
        'q' => (f.qos, w.qos),
        _ => return None,
    })
}

/// A factor as a part of its weight.
fn normalized(value: i64, weight: u32) -> f64 {
    if weight == 0 {
        0.0
    } else {
        value as f64 / f64::from(weight)
    }
}

fn tres_factors(view: &PrioritiesView, row: &PriorityRow, norm: bool) -> String {
    let each = row.factors.tres.iter().filter(|(_, v)| *v != 0);
    let each = each.map(|(name, value)| {
        if norm {
            let weight = view.tres_weights.iter().find(|(n, _)| n == name);
            let part = normalized(*value, weight.map_or(0, |w| w.1));
            format!("{name}={part:.2}")
        } else {
            format!("{name}={value}")
        }
    });
    each.collect::<Vec<_>>().join(",")
}

struct Look<'a> {
    view: &'a PrioritiesView,
    people: People,
    cluster: String,
}

impl Look<'_> {
    /// What a column shows of a job.
    fn value(&self, row: &PriorityRow, letter: char, out: &mut String) {
        let norm = letter.is_ascii_lowercase();
        let _ = match letter {
            'i' => write!(out, "{}", row.job),
            'r' => write!(out, "{}", row.partition),
            'Y' => write!(out, "{}", row.priority),
            'y' => write!(out, "{:.14}", f64::from(row.priority) / f64::from(u32::MAX)),
            // The site factor is for plugins, and none is loaded.
            'S' => write!(out, "0"),
            'n' => write!(out, "{}", row.qos.as_deref().unwrap_or_default()),
            'N' => write!(out, "{}", row.factors.nice),
            'u' => write!(out, "{}", self.people.user(row.uid)),
            'o' => write!(out, "{}", row.account.as_deref().unwrap_or_default()),
            'c' => write!(out, "{}", self.cluster),
            'T' | 't' => write!(out, "{}", tres_factors(self.view, row, norm)),
            _ => match factor(self.view, row, letter) {
                Some((value, weight)) if norm => {
                    write!(out, "{:.7}", normalized(value, weight))
                }
                Some((value, _)) => write!(out, "{value}"),
                None => Ok(()),
            },
        };
    }

    /// The row of weights that `-w` shows.
    fn weight(&self, letter: char, out: &mut String) {
        let w = &self.view.weights;
        let _ = match letter.to_ascii_lowercase() {
            'i' => write!(out, "Weights"),
            's' => write!(out, "1"),
            'a' => write!(out, "{}", w.age),
            'b' => write!(out, "{}", w.assoc),
            'f' => write!(out, "{}", w.fairshare),
            'j' => write!(out, "{}", w.job_size),
            'p' if letter == 'P' => write!(out, "{}", w.partition),
            'q' => write!(out, "{}", w.qos),
            't' => {
                let each = self.view.tres_weights.iter();
                let each = each.map(|(n, w)| format!("{n}={w}"));
                write!(out, "{}", each.collect::<Vec<_>>().join(","))
            }
            _ => Ok(()),
        };
    }
}

/// The format without `-o`: the factors that have a weight.
fn default_format(view: &PrioritiesView, long: bool, norm: bool, weights: bool) -> String {
    let w = &view.weights;
    let factors = [
        (w.age, 'A'),
        (w.assoc, 'B'),
        (w.fairshare, 'F'),
        (w.job_size, 'J'),
        (w.partition, 'P'),
        (w.qos, 'Q'),
    ];
    let weighted = factors.iter().filter(|(weight, _)| *weight > 0);
    if norm {
        let mut format = "%.15i %9r %10y".to_owned();
        for (_, letter) in weighted {
            let _ = write!(format, " %10{}", letter.to_ascii_lowercase());
        }
        if !view.tres_weights.is_empty() {
            format.push_str(" %20t");
        }
        return format;
    }
    let mut format = "%.15i %9r".to_owned();
    if long {
        format.push_str(" %.8u %.8o");
    }
    format.push_str(" %.10Y %.10S");
    for (_, letter) in weighted {
        let _ = write!(format, " %.10{letter}");
    }
    let tres = !view.tres_weights.is_empty();
    if long {
        let qos = w.qos > 0 || weights;
        if qos {
            format = format.replace(" %.10Q", " %.10n %.10Q");
        }
        format.push_str(" %.11N %.20T");
    } else if tres {
        format.push_str(" %20T");
    }
    format
}

/// What the options choose.
#[derive(Debug, Default)]
struct Wanted {
    jobs: Vec<u32>,
    users: Vec<u32>,
    user_masks: Vec<String>,
    partitions: Vec<String>,
}

fn matching<'a>(view: &'a PrioritiesView, wanted: &Wanted) -> Vec<&'a PriorityRow> {
    let among = |list: &[u32], value| list.is_empty() || list.contains(&value);
    let people = People::default();
    let rows = view.jobs.iter().filter(|row| {
        among(&wanted.jobs, row.job.0)
            && (wanted.user_masks.is_empty() && wanted.users.is_empty()
                || wanted.users.contains(&row.uid)
                || !wanted.user_masks.is_empty()
                    && crate::glob::any(&wanted.user_masks, &people.user(row.uid)))
            && (wanted.partitions.is_empty()
                || crate::glob::any(&wanted.partitions, &row.partition))
    });
    rows.collect()
}

/// Sorts by the letters of `-S`, each perhaps after `-` or `+` and `%`.
fn sort(rows: &mut [&PriorityRow], order: &str, look: &Look<'_>) {
    let mut keys = Vec::new();
    for word in order.split(',') {
        let descending = word.starts_with('-');
        let letter = word
            .trim_start_matches(['+', '-', '%', '.'])
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .chars()
            .next();
        keys.extend(letter.map(|l| (l, descending)));
    }
    let compare = |a: &PriorityRow, b: &PriorityRow, letter: char| -> Ordering {
        let (mut x, mut y) = (String::new(), String::new());
        look.value(a, letter, &mut x);
        look.value(b, letter, &mut y);
        match (x.parse::<f64>(), y.parse::<f64>()) {
            (Ok(x), Ok(y)) => x.total_cmp(&y),
            _ => x.cmp(&y),
        }
    };
    rows.sort_by(|a, b| {
        let found = keys.iter().find_map(|&(letter, descending)| {
            let order = compare(a, b, letter);
            let order = if descending { order.reverse() } else { order };
            (order != Ordering::Equal).then_some(order)
        });
        found.unwrap_or_else(|| a.job.cmp(&b.job))
    });
}

fn render(look: &Look<'_>, args: &Args, wanted: &Wanted) -> Result<String, Stop> {
    let view = look.view;
    let weights = args.has("weights");
    let env = std::env::var("SPRIO_FORMAT").ok();
    let format = args.get("format").map(str::to_owned).or(env);
    let format =
        format.unwrap_or_else(|| default_format(view, args.has("long"), args.has("norm"), weights));
    let (layout, unknown) = Layout::percent(&format, |c| header(c).map(|_| c));
    if let Some(letter) = unknown.first() {
        let what = format!("Invalid format specification: {letter}");
        return Err(Stop::error("sprio", what));
    }
    let mut out = String::new();
    if !args.has("noheader") {
        layout.line(&mut out, |letter, value| {
            value.push_str(header(letter).unwrap_or_default());
            false
        });
    }
    if weights {
        layout.line(&mut out, |letter, value| {
            look.weight(letter, value);
            false
        });
        return Ok(out);
    }
    let mut rows = matching(view, wanted);
    sort(&mut rows, args.get("sort").unwrap_or("i"), look);
    for row in rows {
        layout.line(&mut out, |letter, value| {
            look.value(row, letter, value);
            false
        });
    }
    Ok(out)
}

fn wanted(args: &Args) -> Result<Wanted, Stop> {
    let bad = |what: &str, value: &str| Stop::error("sprio", format!("Invalid {what}: {value}"));
    let jobs = items(args.get("jobs")).chain(args.operands.iter().flat_map(|s| items(Some(s))));
    let jobs = jobs
        .map(|j| j.parse().map_err(|_| bad("job id", j)))
        .collect::<Result<_, _>>()?;
    let mut users = Vec::new();
    let mut user_masks = Vec::new();
    for user in [args.get("user"), args.get("users")] {
        for name in crate::glob::list(user).map_err(|why| Stop::error("sprio", why))? {
            if crate::glob::magic(&name) {
                user_masks.push(name);
            } else {
                users.push(uid(&name).ok_or_else(|| bad("user", &name))?);
            }
        }
    }
    let partitions =
        crate::glob::list(args.get("partition")).map_err(|e| Stop::error("sprio", e))?;
    Ok(Wanted {
        jobs,
        users,
        user_masks,
        partitions,
    })
}

/// Runs `sprio` and returns the exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let args = match Args::command("sprio", OPTIONS, HELP, args, &[]) {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    let wanted = match wanted(&args) {
        Ok(wanted) => wanted,
        Err(stop) => return stop.report(),
    };
    let target = match multi::single("sprio", args.get("cluster").or(args.get("clusters"))) {
        Ok(target) => target,
        Err(status) => return status,
    };
    let answer = target.connect().and_then(|mut c| {
        let cluster = c.config()?.name;
        Ok((c.ask(Query::Priorities)?, cluster))
    });
    let (view, cluster) = match answer {
        Ok((Answer::Priorities(view), cluster)) => (view, cluster),
        Ok(_) => return Stop::error("sprio", "Unexpected message received").report(),
        Err(why) => return Stop::error("sprio", why).report(),
    };
    let look = Look {
        view: &view,
        people: People::default(),
        cluster,
    };
    match render(&look, &args, &wanted) {
        Ok(text) => {
            crate::emit(&text);
            0
        }
        Err(stop) => stop.report(),
    }
}
