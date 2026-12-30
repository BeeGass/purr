//! `scrontab`: install, edit, list, or remove controller-durable UTC recurring jobs.

use std::io::{self, Read, Write};
use std::process::Command;

use purr_core::ids::BlobId;
use purr_core::msg::{Reply, Request};
use purr_core::scron::{CrontabEntryUpload, CrontabUpload, Schedule};
use purr_core::spec::JobKind;
use purr_core::view::{Answer, Query};

use crate::args::{self, Args};
use crate::ctl::{Controller, CtlError};
use crate::launch::{self, Cmd, Given, Settings, Source, read_args};
use crate::opts::Order;
use crate::{Stop, complain};

const OPTIONS: &str = "edit:e help:h list:l remove:r usage: user=u version:V";

/// Usage text printed for `scrontab --help` and `scrontab --usage`.
pub const HELP: &str = "\
Usage: scrontab [options] [file]
  -e, --edit              edit the crontab using $VISUAL, $EDITOR, or vi
  -l, --list              print the current crontab
  -r, --remove            remove the current crontab
  -u, --user=USER         select another user's crontab (operators only)
      --help, --usage     this text
  -V, --version           the version

Each entry uses a 5-field UTC cron schedule (or @hourly/@daily/@weekly/@monthly/@yearly)
preceded by optional #SCRON batch directives. Use '-' as file to read from stdin.
";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    Edit,
    List,
    Remove,
    File(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedArgs {
    mode: Mode,
    user: Option<u32>,
}

/// Runs `scrontab` and returns its exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let parsed = match parse_cli(args, args::uid) {
        Ok(parsed) => parsed,
        Err(stop) => return stop.report(),
    };
    let result = match parsed.mode {
        Mode::List => list(parsed.user),
        Mode::Remove => remove(parsed.user),
        Mode::Edit => edit(parsed.user),
        Mode::File(path) => install_file(&path, parsed.user),
    };
    match result {
        Ok(code) => code,
        Err(msg) => {
            complain!("scrontab", "{msg}");
            1
        }
    }
}

fn parse_cli(
    args: Vec<String>,
    lookup_uid: impl Fn(&str) -> Option<u32>,
) -> Result<ParsedArgs, Stop> {
    let parsed = Args::command("scrontab", OPTIONS, HELP, args, &[])?;
    let user = parsed
        .get("user")
        .map(|name| {
            lookup_uid(name)
                .ok_or_else(|| Stop::error("scrontab", format_args!("Invalid user: {name}")))
        })
        .transpose()?;
    let edit_flag = parsed.has("edit");
    let list_flag = parsed.has("list");
    let remove_flag = parsed.has("remove");
    if parsed.operands.len() > 1 {
        return Err(Stop::error("scrontab", "expected at most one crontab file"));
    }
    let mode = match (
        edit_flag,
        list_flag,
        remove_flag,
        parsed.operands.into_iter().next(),
    ) {
        (false, false, false, Some(file)) => Mode::File(file),
        (true, false, false, None) => Mode::Edit,
        (false, true, false, None) => Mode::List,
        (false, false, true, None) => Mode::Remove,
        (false, false, false, None) => {
            return Err(Stop::Fail(format!(
                "scrontab: error: specify one of -e, -l, -r, or a crontab file\n{HELP}"
            )));
        }
        (true, true | false, _, _)
        | (false, true, true | false, _)
        | (false, false, true, Some(_)) => {
            return Err(Stop::error(
                "scrontab",
                "options -e, -l, -r, and a crontab file are mutually exclusive",
            ));
        }
    };
    Ok(ParsedArgs { mode, user })
}

fn fetch_crontab(ctl: &mut Controller, target: Option<u32>) -> Result<Option<Vec<u8>>, CtlError> {
    match ctl.ask(Query::Crontab(target))? {
        Answer::Crontab(raw) => Ok(raw),
        Answer::Jobs(_)
        | Answer::Queue(_)
        | Answer::Cluster(_)
        | Answer::Config(_)
        | Answer::Stats(_)
        | Answer::History(_)
        | Answer::Script(_)
        | Answer::Pong { .. }
        | Answer::Explained(_)
        | Answer::News(_)
        | Answer::Scopes(..)
        | Answer::Accounts(_)
        | Answer::Priorities(_)
        | Answer::Report(_)
        | Answer::Accounting(_)
        | Answer::Bundle(_)
        | Answer::ConfigFile(..)
        | Answer::Triggers(_)
        | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
    }
}

fn list(target: Option<u32>) -> Result<i32, String> {
    let mut ctl = Controller::connect().map_err(|err| err.to_string())?;
    let Some(raw) = fetch_crontab(&mut ctl, target).map_err(|err| err.to_string())? else {
        complain!("scrontab", "no crontab installed");
        return Ok(1);
    };
    let mut out = io::stdout().lock();
    match out.write_all(&raw).and_then(|()| out.flush()) {
        Ok(()) => Ok(0),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(0),
        Err(err) => Err(format!("failed to write crontab: {err}")),
    }
}

fn remove(target: Option<u32>) -> Result<i32, String> {
    let mut ctl = Controller::connect().map_err(|err| err.to_string())?;
    let reply = ctl
        .request(Request::RemoveCrontab(target))
        .map_err(|err| err.to_string())?;
    check_reply(reply)?;
    Ok(0)
}

fn install_file(path: &str, target: Option<u32>) -> Result<i32, String> {
    let text = if path == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|err| format!("unable to read stdin: {err}"))?;
        buf
    } else {
        std::fs::read_to_string(path)
            .map_err(|err| format!("unable to read crontab file {path}: {err}"))?
    };
    let upload = parse_crontab(&text, target)?;
    let mut ctl = Controller::connect().map_err(|err| err.to_string())?;
    let reply = ctl
        .request(Request::SetCrontab(Box::new(upload)))
        .map_err(|err| err.to_string())?;
    check_reply(reply)?;
    Ok(0)
}

fn edit(target: Option<u32>) -> Result<i32, String> {
    let mut ctl = Controller::connect().map_err(|err| err.to_string())?;
    let current = fetch_crontab(&mut ctl, target)
        .map_err(|err| err.to_string())?
        .unwrap_or_default();
    let mut temp = tempfile::Builder::new()
        .prefix("scrontab.")
        .suffix(".txt")
        .tempfile()
        .map_err(|err| format!("unable to create temporary file: {err}"))?;
    temp.write_all(&current)
        .and_then(|()| temp.flush())
        .map_err(|err| format!("unable to write temporary file: {err}"))?;

    let editor = choose_editor(|name| std::env::var(name).ok());
    let parts = split_words(&editor).map_err(|why| format!("invalid editor command: {why}"))?;
    let Some((program, editor_args)) = parts.split_first() else {
        return Err("editor command is empty".into());
    };
    let status = Command::new(program)
        .args(editor_args)
        .arg(temp.path())
        .status()
        .map_err(|err| format!("unable to run editor {program}: {err}"))?;
    if !status.success() {
        return Err("editor exited with non-zero status; crontab unchanged".into());
    }

    let updated = std::fs::read_to_string(temp.path())
        .map_err(|err| format!("unable to read edited crontab: {err}"))?;
    if updated.as_bytes() == current.as_slice() {
        return Ok(0);
    }
    let upload = parse_crontab(&updated, target)?;
    let reply = ctl
        .request(Request::SetCrontab(Box::new(upload)))
        .map_err(|err| err.to_string())?;
    check_reply(reply)?;
    Ok(0)
}

fn check_reply(reply: Reply) -> Result<(), String> {
    match reply {
        Reply::Failed(list) if list.is_empty() => Ok(()),
        Reply::Failed(list) => Err(list
            .into_iter()
            .map(|(_, err)| err.to_string())
            .collect::<Vec<_>>()
            .join("; ")),
        Reply::Refused(err) => Err(err.to_string()),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(..)
        | Reply::TriggerSet(_) => Err("unexpected reply from controller".into()),
    }
}

fn choose_editor(var: impl Fn(&str) -> Option<String>) -> String {
    var("VISUAL")
        .filter(|value| !value.is_empty())
        .or_else(|| var("EDITOR").filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "vi".to_owned())
}

/// Split a `#SCRON` directive or editor command on whitespace, honoring quotes,
/// backslash escapes, and unquoted `#` comments.
fn split_words(line: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        let special = |next: &char| next.is_whitespace() || matches!(next, '"' | '\'' | '\\');
        match ch {
            '\\' if quote.is_none() && chars.peek().is_none() => {
                return Err("unfinished backslash escape");
            }
            '\\' if chars.peek().is_some_and(special) => {
                if let Some(escaped) = chars.next() {
                    word.get_or_insert_default().push(escaped);
                }
            }
            _ if Some(ch) == quote => quote = None,
            _ if quote.is_some() => word.get_or_insert_default().push(ch),
            '"' | '\'' => {
                quote = Some(ch);
                word.get_or_insert_default();
            }
            '#' => break,
            _ if ch.is_whitespace() => {
                if let Some(done) = word.take() {
                    words.push(done);
                }
            }
            _ => word.get_or_insert_default().push(ch),
        }
    }
    if quote.is_some() {
        return Err("unterminated quote");
    }
    if let Some(done) = word {
        words.push(done);
    }
    Ok(words)
}

fn split_schedule_and_command(line: &str) -> Result<(&str, &str), &'static str> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('@') {
        let Some(pos) = trimmed.find(char::is_whitespace) else {
            return Err("missing command after schedule alias");
        };
        let (alias, rest) = trimmed.split_at(pos);
        let command = rest.trim();
        if command.is_empty() {
            return Err("missing command after schedule alias");
        }
        return Ok((alias, command));
    }
    let mut fields = 0_usize;
    let mut in_field = false;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_whitespace() {
            if in_field {
                fields += 1;
                in_field = false;
                if fields == 5 {
                    let sched = trimmed[..idx].trim();
                    let command = trimmed[idx..].trim();
                    if command.is_empty() {
                        return Err("missing command after cron schedule");
                    }
                    return Ok((sched, command));
                }
            }
        } else {
            in_field = true;
        }
    }
    Err("expected 5 cron fields followed by a command")
}

fn build_entry(
    lineno: usize,
    entry_index: usize,
    schedule: Schedule,
    command: String,
    opts: Vec<Given>,
    tz: Option<String>,
) -> Result<CrontabEntryUpload, String> {
    let mut set = Settings::default();
    set.apply_all(Cmd::Sbatch, Source::Script, &opts)
        .map_err(|halt| format!("line {lineno}: invalid #SCRON option (exit {})", halt.0))?;
    if set.run_as.is_some() {
        return Err(format!(
            "line {lineno}: #SCRON does not allow --uid or --gid"
        ));
    }
    if set.begin.is_some() {
        return Err(format!("line {lineno}: #SCRON does not allow --begin"));
    }
    if set.key.is_some() {
        return Err(format!("line {lineno}: #SCRON does not allow --key"));
    }
    if set.race_group.is_some() || set.scope.is_some() {
        return Err(format!(
            "line {lineno}: #SCRON does not allow --scope or --race-group"
        ));
    }
    set.gpu_counts(Cmd::Sbatch)
        .map_err(|halt| format!("line {lineno}: invalid GPU option (exit {})", halt.0))?;
    launch::check_values(Cmd::Sbatch, &set)
        .map_err(|halt| format!("line {lineno}: invalid #SCRON value (exit {})", halt.0))?;
    set.place();
    let name = set
        .name
        .clone()
        .unwrap_or_else(|| format!("scrontab-{entry_index}"));
    let mut spec = set
        .job_spec(
            Cmd::Sbatch,
            JobKind::Batch,
            name,
            vec![command.clone()],
            &[],
        )
        .map_err(|halt| format!("line {lineno}: invalid job specification (exit {})", halt.0))?;
    spec.submit_line = format!("scrontab: {command}");
    spec.script = None;
    spec.env = BlobId::default();
    Ok(CrontabEntryUpload {
        schedule,
        command,
        spec,
        tz,
    })
}

/// Parse raw crontab text with `#SCRON` directives into a validated [`CrontabUpload`].
fn parse_crontab(text: &str, target: Option<u32>) -> Result<CrontabUpload, String> {
    if text.contains('\0') {
        return Err("crontab cannot contain NUL bytes".into());
    }
    if text.contains("\r\n") {
        return Err("crontab contains DOS line breaks (\\r\\n); use UNIX line breaks (\\n)".into());
    }
    let mut pending: Vec<Given> = Vec::new();
    let mut current_tz: Option<String> = None;
    let mut entries: Vec<CrontabEntryUpload> = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("CRON_TZ=") {
            let zone = val.trim();
            if zone.is_empty() {
                current_tz = None;
            } else {
                purr_core::scron::TzRule::parse(zone)
                    .map_err(|err| format!("line {lineno}: {err}"))?;
                current_tz = Some(zone.to_owned());
            }
            continue;
        }
        if let Some(after) = trimmed.strip_prefix("#SCRON")
            && (after.is_empty() || after.starts_with(char::is_whitespace))
        {
            let words = split_words(after).map_err(|why| format!("line {lineno}: {why}"))?;
            if words.is_empty() {
                continue;
            }
            let (opts, operands) = read_args(Cmd::Sbatch, Order::Any, words).map_err(|halt| {
                format!("line {lineno}: invalid #SCRON directive (exit {})", halt.0)
            })?;
            if let Some(extra) = operands.first() {
                return Err(format!(
                    "line {lineno}: unexpected argument '{extra}' in #SCRON directive"
                ));
            }
            pending.extend(opts);
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }
        let (sched_str, command) =
            split_schedule_and_command(trimmed).map_err(|why| format!("line {lineno}: {why}"))?;
        let schedule = Schedule::parse(sched_str).map_err(|err| format!("line {lineno}: {err}"))?;
        let opts = std::mem::take(&mut pending);
        entries.push(build_entry(
            lineno,
            entries.len(),
            schedule,
            command.to_owned(),
            opts,
            current_tz.clone(),
        )?);
    }
    if !pending.is_empty() {
        return Err("dangling #SCRON directives with no following schedule entry".into());
    }
    Ok(CrontabUpload {
        uid: target,
        raw: text.as_bytes().to_vec(),
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn fake_uid(name: &str) -> Option<u32> {
        match name {
            "alice" => Some(1000),
            _ => name.parse().ok(),
        }
    }

    #[test]
    fn parses_cli_flags_and_rejects_conflicts() -> Result<(), String> {
        assert_eq!(
            parse_cli(vec_args(&["-e"]), fake_uid).map_err(|_| "edit")?,
            ParsedArgs {
                mode: Mode::Edit,
                user: None,
            }
        );
        assert_eq!(
            parse_cli(vec_args(&["-l", "-u", "alice"]), fake_uid).map_err(|_| "list")?,
            ParsedArgs {
                mode: Mode::List,
                user: Some(1000),
            }
        );
        assert_eq!(
            parse_cli(vec_args(&["-r", "--user=1001"]), fake_uid).map_err(|_| "remove")?,
            ParsedArgs {
                mode: Mode::Remove,
                user: Some(1001),
            }
        );
        assert_eq!(
            parse_cli(vec_args(&["nightly.cron"]), fake_uid).map_err(|_| "file")?,
            ParsedArgs {
                mode: Mode::File("nightly.cron".into()),
                user: None,
            }
        );
        assert_eq!(
            parse_cli(vec_args(&["-"]), fake_uid).map_err(|_| "stdin")?,
            ParsedArgs {
                mode: Mode::File("-".into()),
                user: None,
            }
        );
        assert!(matches!(
            parse_cli(vec_args(&["--help"]), fake_uid),
            Err(Stop::Print(_))
        ));
        assert!(matches!(
            parse_cli(vec_args(&["--version"]), fake_uid),
            Err(Stop::Print(_))
        ));
        for bad in [
            &[][..],
            &["-e", "-l"][..],
            &["-r", "file.cron"][..],
            &["a.cron", "b.cron"][..],
            &["-u", "nobody"][..],
            &["--bogus"][..],
        ] {
            assert!(
                matches!(parse_cli(vec_args(bad), fake_uid), Err(Stop::Fail(_))),
                "expected failure for {bad:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn parses_scron_directives_comments_and_aliases() -> Result<(), String> {
        let text = "\
# leading comment
  # indented comment
#SCRON -p gpu -t 00:10:00 --cpus-per-task=2 --comment=\"nightly # job\" # trailing comment
# comment between directive and entry
0 2 * * * echo hello world

#SCRON --job-name=weekly-check
@weekly /usr/bin/check --flag
";
        let upload = parse_crontab(text, Some(1000))?;
        assert_eq!(upload.uid, Some(1000));
        assert_eq!(upload.raw, text.as_bytes());
        assert_eq!(upload.entries.len(), 2);

        let first = &upload.entries[0];
        assert_eq!(
            first.schedule,
            Schedule::parse("0 2 * * *").map_err(|e| e.to_string())?
        );
        assert_eq!(first.command, "echo hello world");
        assert_eq!(first.spec.partitions, vec!["gpu".to_owned()]);
        assert_eq!(first.spec.res.cpus_per_task, Some(2));
        assert_eq!(first.spec.comment.as_deref(), Some("nightly # job"));
        assert_eq!(first.spec.name, "scrontab-0");
        assert_eq!(first.spec.script, None);
        assert_eq!(first.spec.env, BlobId::default());

        let second = &upload.entries[1];
        assert_eq!(
            second.schedule,
            Schedule::parse("@weekly").map_err(|e| e.to_string())?
        );
        assert_eq!(second.command, "/usr/bin/check --flag");
        assert_eq!(second.spec.name, "weekly-check");
        assert_eq!(second.spec.partitions, [] as [String; 0]);
        Ok(())
    }

    #[test]
    fn split_words_handles_quotes_escapes_and_comments() -> Result<(), String> {
        let parsed = split_words(" -p main --comment=\"a # b\" --name='c d' foo\\ bar # ignored")
            .map_err(str::to_owned)?;
        assert_eq!(
            parsed,
            vec!["-p", "main", "--comment=a # b", "--name=c d", "foo bar"]
        );
        assert!(split_words("--comment=\"unterminated").is_err());
        assert!(split_words("trailing\\").is_err());
        Ok(())
    }

    #[test]
    fn rejects_bad_schedules_and_forbidden_directives() {
        for bad in [
            "60 * * * * echo bad\n",
            "* * * * echo too-few\n",
            "0 2 * * *\n",
            "@daily\n",
            "5-2 * * * * echo rev\n",
            "#SCRON -p gpu\n",
            "#SCRON --begin=now+1hour\n0 * * * * echo hi\n",
            "#SCRON --key=dup\n0 * * * * echo hi\n",
            "#SCRON --uid=0\n0 * * * * echo hi\n",
            "#SCRON --scope=agent/a\n0 * * * * echo hi\n",
            "#SCRON stray\n0 * * * * echo hi\n",
            "#SCRON --unknown-flag\n0 * * * * echo hi\n",
            "0 * * * * echo dos\r\n",
            "0 * * * * echo nul\0\n",
        ] {
            assert!(
                parse_crontab(bad, None).is_err(),
                "expected parse error for {bad:?}"
            );
        }
    }

    #[test]
    fn choose_editor_prefers_visual_then_editor_then_vi() {
        assert_eq!(
            choose_editor(|name| match name {
                "VISUAL" => Some("nano -w".into()),
                "EDITOR" => Some("ed".into()),
                _ => None,
            }),
            "nano -w"
        );
        assert_eq!(
            choose_editor(|name| match name {
                "VISUAL" => Some(String::new()),
                "EDITOR" => Some("emacs".into()),
                _ => None,
            }),
            "emacs"
        );
        assert_eq!(choose_editor(|_| None), "vi");
    }
}
