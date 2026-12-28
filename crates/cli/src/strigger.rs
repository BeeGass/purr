//! `strigger`: set, inspect, and clear durable controller event triggers.

use std::fmt::Write;

use purr_core::ids::JobId;
use purr_core::msg::{JobSel, Reply, Request};
use purr_core::time::Span;
use purr_core::trigger::{
    JobTrigger, NodeTrigger, TriggerClear, TriggerFilter, TriggerId, TriggerInput, TriggerSpec,
    TriggerTarget, TriggerView,
};
use purr_core::view::{Answer, Query};

use crate::args::{Args, uid as resolve_uid};
use crate::ctl::CtlError;
use crate::{Stop, multi, text};

const OPTIONS: &str = "set:s get:g clear:c jobid=j fini:f time:t timeout: fail: \
offset=o down:d up:u drain:D drained: program=p flags=F user= quiet:Q id=i \
node?n noheader:N cluster=M clusters= help:h usage: version:V";

/// Usage text printed for `--help` and `--usage`.
pub const HELP: &str = "\
Usage: strigger [options]
  -s, --set             set a new event trigger
  -g, --get             display registered triggers
  -c, --clear           clear registered triggers
  -i, --id=ID           trigger ID (for --get or --clear)
  -j, --jobid=ID        job ID for job trigger, filter, or clear
  -n, --node[=NODE]     node trigger (optional node name; omit for all nodes)
  -f, --fini            trigger on job completion
  -t, --time            trigger before job time limit (requires --offset <= 0)
      --timeout         trigger on job timeout
      --fail            trigger on job or node failure
  -d, --down            trigger when a node enters DOWN
  -u, --up              trigger when a node returns to UP
  -D, --drain           trigger when a node enters DRAIN
      --drained         trigger when a draining node finishes its last job
  -o, --offset=SECS     signed offset in seconds (or unit duration like -5m)
  -p, --program=PATH    absolute path to executable program
  -F, --flags=PERM      trigger flags (PERM keeps trigger after firing)
      --user=USER       filter or clear triggers owned by USER (root only)
  -Q, --quiet           suppress non-error output
  -N, --noheader        omit header line from --get output
  -M, --cluster=NAME    cluster to contact
  -h, --help            this text
  -V, --version         the version
";

/// Maximum offset magnitude accepted by the CLI (365 days in milliseconds).
const MAX_OFFSET_MS: u64 = 365 * 86_400 * 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Set {
        cluster: Option<String>,
        input: TriggerInput,
        quiet: bool,
    },
    Get {
        cluster: Option<String>,
        filter: TriggerFilter,
        noheader: bool,
        quiet: bool,
    },
    Clear {
        cluster: Option<String>,
        clear: TriggerClear,
        quiet: bool,
    },
}

fn parse_positive_u32(flag: &str, raw: &str) -> Result<u32, Stop> {
    match raw.trim().parse::<u32>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(Stop::error(
            "strigger",
            format_args!("invalid {flag} value: {raw}"),
        )),
    }
}

fn parse_offset(raw: &str) -> Result<Span, Stop> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Stop::error("strigger", "invalid --offset value: empty"));
    }
    let (sign, rest) = if let Some(r) = trimmed.strip_prefix('-') {
        (-1_i64, r)
    } else if let Some(r) = trimmed.strip_prefix('+') {
        (1_i64, r)
    } else {
        (1_i64, trimmed)
    };
    if rest.is_empty() || rest.starts_with(['+', '-']) {
        return Err(Stop::error(
            "strigger",
            format_args!("invalid --offset value: {raw}"),
        ));
    }
    let secs = purr_conf::grammar::seconds(rest)
        .ok_or_else(|| Stop::error("strigger", format_args!("invalid --offset value: {raw}")))?;
    let ms = secs
        .checked_mul(1000)
        .filter(|&v| v <= MAX_OFFSET_MS)
        .ok_or_else(|| Stop::error("strigger", format_args!("--offset out of range: {raw}")))?;
    let signed = i64::try_from(ms)
        .map_err(|_| Stop::error("strigger", format_args!("--offset out of range: {raw}")))?
        * sign;
    Ok(Span(signed))
}

fn parse_flags(raw: Option<&str>) -> Result<bool, Stop> {
    let Some(raw) = raw else {
        return Ok(false);
    };
    let mut perm = false;
    for part in raw.split(',') {
        let flag = part.trim();
        if flag.is_empty() {
            return Err(Stop::error(
                "strigger",
                format_args!("invalid --flags value: {raw}"),
            ));
        }
        if flag.eq_ignore_ascii_case("PERM") {
            perm = true;
        } else {
            return Err(Stop::error(
                "strigger",
                format_args!("unsupported --flags value: {flag}"),
            ));
        }
    }
    Ok(perm)
}

fn parse_with_uid(raw_args: Vec<String>, caller_uid: u32) -> Result<Action, Stop> {
    let args = Args::command("strigger", OPTIONS, HELP, raw_args, &["node"])?;
    if let Some(extra) = args.operands.first() {
        return Err(Stop::error(
            "strigger",
            format_args!("unexpected argument: {extra}"),
        ));
    }

    let modes = u8::from(args.has("set")) + u8::from(args.has("get")) + u8::from(args.has("clear"));
    if modes != 1 {
        return Err(Stop::error(
            "strigger",
            "specify exactly one of --set, --get, or --clear",
        ));
    }

    let cluster = args
        .get("cluster")
        .or_else(|| args.get("clusters"))
        .map(str::to_owned);
    let quiet = args.has("quiet");
    let noheader = args.has("noheader");

    let target_uid = if let Some(user) = args.get("user") {
        if caller_uid != 0 {
            return Err(Stop::error("strigger", "--user is only permitted for root"));
        }
        let resolved = resolve_uid(user)
            .ok_or_else(|| Stop::error("strigger", format_args!("unknown user: {user}")))?;
        Some(resolved)
    } else {
        None
    };

    let id = match args.get("id") {
        Some(raw) => Some(TriggerId(parse_positive_u32("--id", raw)?)),
        None => None,
    };
    let job = match args.get("jobid") {
        Some(raw) => Some(JobId(parse_positive_u32("--jobid", raw)?)),
        None => None,
    };

    if args.has("set") {
        if let Some(u) = target_uid
            && u != caller_uid
        {
            return Err(Stop::error(
                "strigger",
                "--user cannot be used with --set for a different user",
            ));
        }
        if id.is_some() {
            return Err(Stop::error("strigger", "--id cannot be used with --set"));
        }
        let program = args
            .get("program")
            .ok_or_else(|| Stop::error("strigger", "--program is required with --set"))?;
        if program.is_empty() || !program.starts_with('/') || program.as_bytes().contains(&0) {
            return Err(Stop::error(
                "strigger",
                "--program must be an absolute path without NUL bytes",
            ));
        }
        let offset = match args.get("offset") {
            Some(raw) => parse_offset(raw)?,
            None => Span(0),
        };
        let perm = parse_flags(args.get("flags"))?;

        let has_job_event = args.has("fini") || args.has("time") || args.has("timeout");
        let has_node_event =
            args.has("down") || args.has("up") || args.has("drain") || args.has("drained");
        let has_fail = args.has("fail");

        let is_job = job.is_some() || has_job_event;
        let is_node = args.has("node") || has_node_event;
        if is_job && is_node {
            return Err(Stop::error(
                "strigger",
                "cannot combine job and node trigger options",
            ));
        }

        let target = if is_job {
            let Some(job_id) = job else {
                return Err(Stop::error(
                    "strigger",
                    "--jobid is required for job triggers",
                ));
            };
            let mut chosen = None;
            for (flag, kind) in [
                ("fini", JobTrigger::Fini),
                ("time", JobTrigger::Time),
                ("timeout", JobTrigger::Timeout),
                ("fail", JobTrigger::Fail),
            ] {
                if args.has(flag) {
                    if chosen.is_some() {
                        return Err(Stop::error(
                            "strigger",
                            "specify only one trigger event per --set",
                        ));
                    }
                    chosen = Some(kind);
                }
            }
            let Some(event) = chosen else {
                return Err(Stop::error(
                    "strigger",
                    "specify a job event (--fini, --time, --timeout, or --fail)",
                ));
            };
            if event == JobTrigger::Time && offset.0 > 0 {
                return Err(Stop::error(
                    "strigger",
                    "--offset must be <= 0 for --time triggers",
                ));
            }
            if event != JobTrigger::Time && offset.0 < 0 {
                return Err(Stop::error(
                    "strigger",
                    "--offset must be >= 0 for non---time triggers",
                ));
            }
            TriggerTarget::Job { job: job_id, event }
        } else {
            let mut chosen = None;
            for (flag, kind) in [
                ("down", NodeTrigger::Down),
                ("up", NodeTrigger::Up),
                ("drain", NodeTrigger::Drain),
                ("drained", NodeTrigger::Drained),
                ("fail", NodeTrigger::Fail),
            ] {
                if args.has(flag) {
                    if chosen.is_some() {
                        return Err(Stop::error(
                            "strigger",
                            "specify only one trigger event per --set",
                        ));
                    }
                    chosen = Some(kind);
                }
            }
            let Some(event) = chosen else {
                return Err(Stop::error(
                    "strigger",
                    if has_fail {
                        "specify --jobid for a job --fail trigger or --node for a node --fail trigger"
                    } else {
                        "specify a trigger event (--fini, --time, --timeout, --fail, --down, --up, --drain, or --drained)"
                    },
                ));
            };
            if offset.0 < 0 {
                return Err(Stop::error(
                    "strigger",
                    "--offset must be >= 0 for node triggers",
                ));
            }
            let node = args
                .get("node")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            TriggerTarget::Node { node, event }
        };

        return Ok(Action::Set {
            cluster,
            input: TriggerInput {
                spec: TriggerSpec {
                    target,
                    offset,
                    program: program.to_owned(),
                    perm,
                },
            },
            quiet,
        });
    }

    if args.has("program")
        || args.has("flags")
        || args.has("offset")
        || args.has("node")
        || args.has("fini")
        || args.has("time")
        || args.has("timeout")
        || args.has("fail")
        || args.has("down")
        || args.has("up")
        || args.has("drain")
        || args.has("drained")
    {
        return Err(Stop::error(
            "strigger",
            "--program, --flags, --offset, --node, and event flags are only valid with --set",
        ));
    }

    if args.has("get") {
        return Ok(Action::Get {
            cluster,
            filter: TriggerFilter {
                id,
                job,
                uid: target_uid,
            },
            noheader,
            quiet,
        });
    }

    if id.is_none() && job.is_none() && target_uid.is_none() {
        return Err(Stop::error(
            "strigger",
            "--clear requires --id, --jobid, or --user",
        ));
    }
    Ok(Action::Clear {
        cluster,
        clear: TriggerClear {
            id,
            job,
            uid: target_uid,
        },
        quiet,
    })
}

fn render_triggers(triggers: &[TriggerView], noheader: bool, quiet: bool) -> String {
    if triggers.is_empty() && quiet {
        return String::new();
    }
    let mut out = String::new();
    if !noheader {
        let _ = writeln!(
            out,
            "{:<7} {:<8} {:<12} {:<8} {:<7} {:<6} {:<10} PROGRAM",
            "TRIG_ID", "RES_TYPE", "RES_ID", "EVENT", "OFFSET", "FLAGS", "USER"
        );
    }
    for t in triggers {
        let (res_type, res_id, event) = match &t.spec.target {
            TriggerTarget::Job { job, event } => ("job", job.to_string(), event.name()),
            TriggerTarget::Node { node, event } => (
                "node",
                node.as_deref()
                    .map_or_else(|| "*".to_owned(), |n| text::safe(n).into_owned()),
                event.name(),
            ),
        };
        let flags = if t.spec.perm { "PERM" } else { "-" };
        let user = purr_sys::user::by_uid(t.uid).map_or_else(|| t.uid.to_string(), |u| u.name);
        let program = text::safe(&t.spec.program);
        let _ = writeln!(
            out,
            "{:<7} {:<8} {:<12} {:<8} {:<7} {:<6} {:<10} {program}",
            t.id,
            res_type,
            res_id,
            event,
            t.spec.offset.secs(),
            flags,
            user,
        );
    }
    out
}

fn report_failures(quiet: bool, failures: &[(JobSel, purr_core::msg::ApiError)]) {
    if quiet {
        return;
    }
    for (sel, err) in failures {
        crate::complain!("strigger", "{sel}: {err}");
    }
}

/// Entry point for the `strigger` command.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let caller_uid = rustix::process::getuid().as_raw();
    let action = match parse_with_uid(args, caller_uid) {
        Ok(action) => action,
        Err(stop) => return stop.report(),
    };
    let (cluster, is_get, quiet) = match &action {
        Action::Set { cluster, quiet, .. } | Action::Clear { cluster, quiet, .. } => {
            (cluster.clone(), false, *quiet)
        }
        Action::Get { cluster, quiet, .. } => (cluster.clone(), true, *quiet),
    };
    let list = multi::list(cluster, &|name| std::env::var(name).ok());
    let target = match multi::select_one("strigger", list.as_deref(), is_get) {
        Ok(target) => target,
        Err(status) => return status,
    };
    let mut conn = match target.connect() {
        Ok(conn) => conn,
        Err(why) => {
            if !quiet {
                multi::unreachable("strigger", &target, &why);
            }
            return 1;
        }
    };

    match action {
        Action::Set { input, quiet, .. } => {
            match conn.request(Request::SetTrigger(Box::new(input))) {
                Ok(Reply::TriggerSet(id)) => {
                    if !quiet {
                        crate::emit(&format!("Trigger ID {id}\n"));
                    }
                    0
                }
                Ok(Reply::Refused(err)) => {
                    if !quiet {
                        multi::unreachable("strigger", &target, &CtlError::Refused(err));
                    }
                    1
                }
                Ok(_) => {
                    if !quiet {
                        multi::unreachable("strigger", &target, &CtlError::Unexpected);
                    }
                    1
                }
                Err(why) => {
                    if !quiet {
                        multi::unreachable("strigger", &target, &why);
                    }
                    1
                }
            }
        }
        Action::Get {
            filter,
            noheader,
            quiet,
            ..
        } => match conn.ask(Query::Triggers(filter)) {
            Ok(Answer::Triggers(triggers)) => {
                crate::emit(&render_triggers(&triggers, noheader, quiet));
                0
            }
            Ok(_) => {
                if !quiet {
                    multi::unreachable("strigger", &target, &CtlError::Unexpected);
                }
                1
            }
            Err(why) => {
                if !quiet {
                    multi::unreachable("strigger", &target, &why);
                }
                1
            }
        },
        Action::Clear { clear, quiet, .. } => match conn.request(Request::ClearTrigger(clear)) {
            Ok(Reply::Failed(list)) if list.is_empty() => 0,
            Ok(Reply::Failed(list)) => {
                report_failures(quiet, &list);
                1
            }
            Ok(Reply::Refused(err)) => {
                if !quiet {
                    multi::unreachable("strigger", &target, &CtlError::Refused(err));
                }
                1
            }
            Ok(_) => {
                if !quiet {
                    multi::unreachable("strigger", &target, &CtlError::Unexpected);
                }
                1
            }
            Err(why) => {
                if !quiet {
                    multi::unreachable("strigger", &target, &why);
                }
                1
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::time::Time;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_job_set_flags_and_negative_offset() {
        let parsed = parse_with_uid(
            argv(&[
                "--set",
                "--jobid=42",
                "--time",
                "--offset=-300",
                "--program=/usr/local/bin/warn",
                "--flags=PERM",
                "--quiet",
            ]),
            1000,
        );
        assert_eq!(
            parsed,
            Ok(Action::Set {
                cluster: None,
                input: TriggerInput {
                    spec: TriggerSpec {
                        target: TriggerTarget::Job {
                            job: JobId(42),
                            event: JobTrigger::Time,
                        },
                        offset: Span::from_secs(-300),
                        program: "/usr/local/bin/warn".into(),
                        perm: true,
                    },
                },
                quiet: true,
            })
        );

        let spaced = parse_with_uid(
            argv(&[
                "--set",
                "--jobid",
                "7",
                "--fini",
                "--offset",
                "5m",
                "--program",
                "/bin/true",
            ]),
            1000,
        );
        assert!(matches!(
            spaced,
            Ok(Action::Set {
                input: TriggerInput {
                    spec: TriggerSpec {
                        target: TriggerTarget::Job {
                            job: JobId(7),
                            event: JobTrigger::Fini,
                        },
                        offset: Span(300_000),
                        perm: false,
                        ..
                    },
                },
                quiet: false,
                ..
            })
        ));
    }

    #[test]
    fn parses_node_triggers_with_named_and_wildcard_node() {
        for (flag, expected) in [
            ("--down", NodeTrigger::Down),
            ("--up", NodeTrigger::Up),
            ("--drain", NodeTrigger::Drain),
            ("--drained", NodeTrigger::Drained),
        ] {
            let named = parse_with_uid(
                argv(&["--set", "--node=n0", flag, "--program=/bin/true"]),
                0,
            );
            assert!(matches!(
                named,
                Ok(Action::Set {
                    input: TriggerInput {
                        spec: TriggerSpec {
                            target: TriggerTarget::Node {
                                node: Some(ref n),
                                event,
                            },
                            ..
                        },
                    },
                    ..
                }) if n == "n0" && event == expected
            ));
        }

        let wildcard = parse_with_uid(
            argv(&["--set", "--node", "--down", "--program=/bin/true"]),
            0,
        );
        assert!(matches!(
            wildcard,
            Ok(Action::Set {
                input: TriggerInput {
                    spec: TriggerSpec {
                        target: TriggerTarget::Node {
                            node: None,
                            event: NodeTrigger::Down,
                        },
                        ..
                    },
                },
                ..
            })
        ));
    }

    #[test]
    fn enforces_user_root_only_and_invalid_combinations() {
        // Non-root cannot use --user.
        assert!(matches!(
            parse_with_uid(argv(&["--get", "--user=1001"]), 1000),
            Err(Stop::Fail(_))
        ));
        // Root can use --user on --get and --clear.
        assert_eq!(
            parse_with_uid(argv(&["--get", "--user=1001", "--id=9"]), 0),
            Ok(Action::Get {
                cluster: None,
                filter: TriggerFilter {
                    id: Some(TriggerId(9)),
                    job: None,
                    uid: Some(1001),
                },
                noheader: false,
                quiet: false,
            })
        );
        assert_eq!(
            parse_with_uid(argv(&["--clear", "--user=1001"]), 0),
            Ok(Action::Clear {
                cluster: None,
                clear: TriggerClear {
                    id: None,
                    job: None,
                    uid: Some(1001),
                },
                quiet: false,
            })
        );
        // Root cannot use --user for a different uid with --set.
        assert!(matches!(
            parse_with_uid(
                argv(&[
                    "--set",
                    "--jobid=1",
                    "--fini",
                    "--program=/bin/true",
                    "--user=1001"
                ]),
                0
            ),
            Err(Stop::Fail(_))
        ));
        // Rejects missing mode, multiple modes, positive offset on --time, empty --clear, bad flags.
        assert!(parse_with_uid(argv(&[]), 1000).is_err());
        assert!(parse_with_uid(argv(&["--set", "--get"]), 1000).is_err());
        assert!(
            parse_with_uid(
                argv(&[
                    "--set",
                    "--jobid=1",
                    "--time",
                    "--offset=10",
                    "--program=/bin/true"
                ]),
                1000
            )
            .is_err()
        );
        assert!(parse_with_uid(argv(&["--clear"]), 1000).is_err());
        assert!(
            parse_with_uid(
                argv(&[
                    "--set",
                    "--jobid=1",
                    "--fini",
                    "--flags=BOGUS",
                    "--program=/bin/true"
                ]),
                1000
            )
            .is_err()
        );
        assert!(
            parse_with_uid(
                argv(&["--set", "--jobid=1", "--down", "--program=/bin/true"]),
                1000
            )
            .is_err()
        );
        assert!(
            parse_with_uid(
                argv(&["--set", "--jobid=1", "--fini", "--program=relative"]),
                1000
            )
            .is_err()
        );
    }

    #[test]
    fn renders_table_with_and_without_header() {
        let views = vec![TriggerView {
            id: TriggerId(3),
            uid: 0,
            gid: 0,
            spec: TriggerSpec {
                target: TriggerTarget::Node {
                    node: None,
                    event: NodeTrigger::Down,
                },
                offset: Span::from_secs(0),
                program: "/usr/local/bin/page".into(),
                perm: true,
            },
            created: Time::from_secs(1),
            pending: None,
            fired_count: 0,
        }];
        let with_hdr = render_triggers(&views, false, false);
        assert!(with_hdr.contains("TRIG_ID"));
        assert!(with_hdr.contains("node"));
        assert!(with_hdr.contains('*'));
        assert!(with_hdr.contains("DOWN"));
        assert!(with_hdr.contains("PERM"));
        assert!(with_hdr.contains("/usr/local/bin/page"));

        let no_hdr = render_triggers(&views, true, false);
        assert!(!no_hdr.contains("TRIG_ID"));
        assert_eq!(render_triggers(&[], false, true), "");
    }

    #[test]
    fn parses_signed_offsets_cleanly() {
        assert_eq!(parse_offset("0"), Ok(Span(0)));
        assert_eq!(parse_offset("-60"), Ok(Span::from_secs(-60)));
        assert_eq!(parse_offset("+15"), Ok(Span::from_secs(15)));
        assert_eq!(parse_offset("-5m"), Ok(Span::from_secs(-300)));
        assert!(parse_offset("").is_err());
        assert!(parse_offset("--5").is_err());
        assert!(parse_offset("bogus").is_err());
    }
}
