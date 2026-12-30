//! Locate a task by its step-local rank using the same cluster and owner
//! as the forthcoming step request. Never infer placement from rank order:
//! a subset of the job's nodes may host the step.

use purr_core::ids::JobId;
use purr_core::job::{JobState, StepId};
use purr_core::msg::JobSel;
use purr_core::step::{FromStep, Knock, RankSlot};

use crate::ctl::Target;
use crate::reach;

#[derive(Debug, Default)]
pub(super) struct Shell {
    pub(super) node: Option<String>,
    pub(super) job: String,
    pub(super) pick: Option<Pick>,
    pub(super) command: Vec<String>,
}

#[derive(Debug)]
pub(super) struct Pick {
    rank: u32,
    step: Option<StepId>,
    exact: bool,
}

fn number(text: &str) -> Result<u32, &'static str> {
    if text.bytes().all(|c| c.is_ascii_digit())
        && let Ok(n) = text.parse()
    {
        return Ok(n);
    }
    Err("expected an unsigned decimal rank or step number")
}

/// Accept selectors on either side of the job id. After the command or
/// the first --, all remaining words are literal command arguments.
pub(super) fn parse(
    args: Vec<String>,
    default_rank: Option<u32>,
) -> Result<Option<Shell>, &'static str> {
    let mut shell = Shell::default();
    let mut args = args.into_iter();
    let mut rank = None;
    let mut step = None;
    let mut exact = false;
    while let Some(arg) = args.next() {
        if arg == "--" {
            shell.command.extend(args);
            break;
        }
        let (option, attached) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let mut value = || {
            attached
                .map(str::to_owned)
                .or_else(|| args.next())
                .filter(|s| !s.is_empty())
                .ok_or("missing option value")
        };
        match option {
            "-h" | "--help" if shell.job.is_empty() => return Ok(None),
            "--exact" if default_rank.is_some() => {
                if exact || attached.is_some() {
                    return Err("--exact is a flag and may be given only once");
                }
                exact = true;
            }
            "-w" if shell.job.is_empty() => {
                if shell.node.is_some() {
                    return Err("-w was given twice");
                }
                shell.node = Some(value()?);
            }
            "--rank" => {
                if rank.is_some() {
                    return Err("--rank was given twice");
                }
                rank = Some(number(&value()?)?);
            }
            "--step" => {
                if step.is_some() {
                    return Err("--step was given twice");
                }
                let id = value()?;
                step = Some(if id == "batch" {
                    StepId::Batch
                } else {
                    StepId::Num(number(&id)?)
                });
            }
            _ if shell.job.is_empty() && arg.starts_with('-') => return Err("unknown option"),
            _ if shell.job.is_empty() => shell.job = arg,
            _ => {
                shell.command.push(arg);
                shell.command.extend(args);
                break;
            }
        }
    }
    if shell.job.is_empty() {
        return Err("missing job id");
    }
    let rank = rank.or(default_rank);
    if step.is_some() && rank.is_none() {
        return Err("--step requires --rank");
    }
    if let Some(rank) = rank {
        if number(&shell.job).is_err() || shell.job.parse::<u32>() == Ok(0) {
            return Err("--rank requires a positive numeric job id");
        }
        if shell.node.is_some() {
            return Err("use -w or --rank, since the rank selects the node");
        }
        shell.pick = Some(Pick { rank, step, exact });
    }
    Ok(Some(shell))
}

impl Pick {
    pub(super) fn pin(
        &self,
        home: &Target,
        slot: RankSlot,
        node: &str,
    ) -> Result<Option<[u8; 32]>, String> {
        if !self.exact {
            return Ok(None);
        }
        match reach::ask(home, node, &Knock::DebugPin(slot)) {
            Ok(FromStep::DebugPin(seen, pin)) if seen == slot => Ok(Some(pin)),
            Ok(FromStep::Refused(why)) => Err(format!("{node}: {why}")),
            Ok(_) => Err(format!("{node}: unexpected or stale exact rank response")),
            Err(e) => Err(format!("{node}: cannot verify exact rank runtime: {e}")),
        }
    }

    pub(super) fn find(&self, home: &Target, id: JobId) -> Result<(RankSlot, String), String> {
        if self.exact
            && (crate::agent::scope().is_some() || std::env::var_os("SLURM_JWT").is_some())
        {
            return Err("exact debugging requires the unscoped Unix owner".into());
        }
        let jobs = home
            .connect()
            .and_then(|mut c| c.look_up(vec![JobSel::job(id)]))
            .map_err(|e| e.to_string())?;
        let job = jobs
            .jobs
            .iter()
            .find(|j| j.id == id)
            .ok_or("no visible job with this id")?;
        if jobs.me != job.spec.cred.uid {
            return Err("only the job owner can select a rank".into());
        }
        if self.exact && (job.spec.scope.is_some() || job.spec.tenant.is_some()) {
            return Err("scoped and tenant jobs do not accept exact debugging".into());
        }
        let alloc = job
            .alloc
            .as_ref()
            .filter(|_| job.state == JobState::Running && job.ending.is_none())
            .ok_or("the job is not running")?;
        let run = job.run();
        let mut found = Vec::new();
        for (node, part) in alloc.nodes.iter().enumerate() {
            if !job.active.contains(node) {
                continue;
            }
            let name = jobs
                .names
                .nodes
                .get(part.node.idx())
                .ok_or("unknown allocation node")?;
            let asked = Knock::RankSlots(run, self.rank);
            let answer = reach::ask(home, name, &asked)
                .map_err(|e| format!("{name}: cannot verify rank placement: {e}"))?;
            let slots = match answer {
                FromStep::RankSlots(slots) => slots,
                FromStep::Refused(why) => return Err(format!("{name}: {why}")),
                FromStep::Waiting
                | FromStep::Granted { .. }
                | FromStep::Started
                | FromStep::Output { .. }
                | FromStep::TaskExit { .. }
                | FromStep::Ended { .. }
                | FromStep::Usage(_)
                | FromStep::Mpi(_)
                | FromStep::Took(_)
                | FromStep::StepUsage(_)
                | FromStep::Watching(_)
                | FromStep::Skipped(_)
                | FromStep::Residents(_)
                | FromStep::Holder(_)
                | FromStep::Adopted
                | FromStep::MeasuredSteps(_)
                | FromStep::Ready(..)
                | FromStep::Notified(_)
                | FromStep::DebugPin(..)
                | FromStep::X11Open { .. }
                | FromStep::X11Data { .. }
                | FromStep::X11Close { .. } => {
                    return Err(format!("unexpected rank lookup response from {name}"));
                }
            };
            for slot in slots {
                if slot.node as usize != node || slot.run != run || slot.rank != self.rank {
                    return Err(format!(
                        "{name}: rank lookup disagrees with the current allocation"
                    ));
                }
                if self.step.is_none_or(|s| s == slot.step) {
                    found.push((slot, name.clone()));
                }
            }
        }
        // A batch wrapper and its only numbered step both have a rank 0.
        // Explicit --step batch always selects the wrapper.
        if self.step.is_none() && found.iter().any(|(s, _)| matches!(s.step, StepId::Num(_))) {
            found.retain(|(s, _)| s.step != StepId::Batch);
        }
        match found.len() {
            0 => Err(format!("no live task at rank {} in job {id}", self.rank)),
            1 => Ok(found.remove(0)),
            _ => Err(format!(
                "rank {} is active in multiple steps, specify --step",
                self.rank
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_falls_back_to_an_unbound_shell() {
        let read = |s: &str| parse(s.split_whitespace().map(str::to_owned).collect(), Some(0));
        let shell = read("44 --step batch -- echo --rank 7").unwrap().unwrap();
        let pick = shell.pick.unwrap();
        assert_eq!((pick.rank, pick.step), (0, Some(StepId::Batch)));
        assert_eq!(shell.command, ["echo", "--rank", "7"]);
        let shell = read("44 --rank 3").unwrap().unwrap();
        assert_eq!(shell.pick.unwrap().rank, 3);
        let shell = read("--exact 44 --step 0 -- echo --exact")
            .unwrap()
            .unwrap();
        assert!(shell.pick.unwrap().exact);
        assert_eq!(shell.command, ["echo", "--exact"]);
        assert!(read("44 --exact=true").is_err());
        assert!(read("44 --exact --exact").is_err());
        assert!(!read("44 -- --exact").unwrap().unwrap().pick.unwrap().exact);
        for line in ["-w n0 44", "0", "44 --rank 1 --rank 2", "44 --step -1"] {
            assert!(read(line).is_err(), "{line}");
        }
    }

    #[test]
    fn selectors_leave_command_arguments_untouched() {
        let read = |s: &str| parse(s.split_whitespace().map(str::to_owned).collect(), None);
        for line in [
            "--rank 1 --step=batch 44 -- echo --rank=9",
            "44 --rank=1 --step batch echo --rank=9",
        ] {
            let shell = read(line).unwrap().unwrap();
            let pick = shell.pick.unwrap();
            assert_eq!((pick.rank, pick.step), (1, Some(StepId::Batch)));
            assert_eq!(shell.command, ["echo", "--rank=9"]);
        }
        for line in [
            "--step 1 44",
            "--rank -1 44",
            "--rank 4294967296 44",
            "--rank 0 --rank 1 44",
            "-w n0 --rank=0 44",
            "--rank= 44",
            "--rank 0 0",
            "--rank 0 5_1",
            "--rank 0 --step=+1 44",
        ] {
            assert!(read(line).is_err(), "{line}");
        }
    }
}
