//! Shell completion generators (`bash`, `zsh`, `fish`, `powershell`) for `purr` and its Slurm
//! command links.

use crate::emit;

/// Usage text for `purr completions`.
pub const HELP: &str = "\
usage: purr completions <bash | zsh | fish | powershell>

Prints a shell completion script for purr and the Slurm commands linked by `purr links`:

  bash        purr completions bash       > ~/.local/share/bash-completion/completions/purr
  zsh         purr completions zsh        > ~/.zfunc/_purr
  fish        purr completions fish       > ~/.config/fish/completions/purr.fish
  powershell  purr completions powershell >> $PROFILE
";

const BASH_SCRIPT: &str = r#"_purr_completions() {
    local cur prev words cword
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    local subcommands="run batch group image service shell sdebug rerun outcome artifact sweep pool progress yield checkpoint queue why logs wait status cancel undo history top stacks gpus fit events replay agent federation off on daemon ctld noded mps-broker cxl-blocks mig-layout tenant-fabric login doctor init check import-slurm plugin rest adopt hardware keygen links completions version help sacct sacctmgr salloc sattach sbatch sbcast scancel scontrol scrontab sdiag sinfo sprio squeue sreport sshare srun sstat strigger"
    local common_flags="--json --json=v1 --help -h --version -V --cpus --mem --time --gpus --shards --name --partition -p --account -A --qos -q --reservation --wckey --output -o --error -e --chdir -D --nodes -N --ntasks -n --cpus-per-task -c --gres --dependency -d"

    if [[ ${COMP_CWORD} -eq 1 ]]; then
        if [[ ${cur} == -* ]]; then
            COMPREPLY=( $(compgen -W "--json --json=v1 --help -h --version -V" -- "${cur}") )
        else
            COMPREPLY=( $(compgen -W "${subcommands}" -- "${cur}") )
        fi
        return 0
    fi

    if [[ ${prev} == "completions" ]]; then
        COMPREPLY=( $(compgen -W "bash zsh fish powershell" -- "${cur}") )
        return 0
    fi

    if [[ ${cur} == -* ]]; then
        COMPREPLY=( $(compgen -W "${common_flags}" -- "${cur}") )
        return 0
    fi
}

_purr_slurm_completions() {
    local cur="${COMP_WORDS[COMP_CWORD]}"
    local cmd="${COMP_WORDS[0]##*/}"
    local flags="--help --usage --version --purr-json -M --clusters"
    case "${cmd}" in
        sbatch|srun|salloc)
            flags="${flags} -J --job-name -p --partition -A --account -q --qos -N --nodes -n --ntasks -c --cpus-per-task --mem --mem-per-cpu -t --time --gres --gpus -d --dependency -o --output -e --error -D --chdir --reservation --wckey --array --wrap --wait --exclusive --het-group"
            ;;
        squeue)
            flags="${flags} -u --user -p --partition -t --states -j --jobs -n --name -o --format -O --Format -l --long -h --noheader -S --sort --me --json --yaml"
            ;;
        sinfo)
            flags="${flags} -p --partition -n --nodes -t --states -o --format -O --Format -N --Node -l --long -h --noheader -s --summarize --json --yaml"
            ;;
        scancel)
            flags="${flags} -u --user -p --partition -t --state -n --name -s --signal -f --full -b --batch -i --interactive -v --verbose"
            ;;
        scontrol)
            if [[ ${COMP_CWORD} -eq 1 && ${cur} != -* ]]; then
                COMPREPLY=( $(compgen -W "show update hold release requeue suspend resume cancel_reboot ping reconfigure wait_job write" -- "${cur}") )
                return 0
            fi
            flags="${flags} -a --all -d --details -o --oneliner --json --yaml"
            ;;
        sacct)
            flags="${flags} -j --jobs -u --user -A --accounts -p --parsable -P --parsable2 -o --format -S --starttime -E --endtime -s --state -a --allusers -X --allocations -n --noheader --json --yaml"
            ;;
        sacctmgr)
            if [[ ${COMP_CWORD} -eq 1 && ${cur} != -* ]]; then
                COMPREPLY=( $(compgen -W "add show list modify delete archive dump load" -- "${cur}") )
                return 0
            fi
            flags="${flags} -i --immediate -n --noheader -p --parsable -P --parsable2 -s --associations --json"
            ;;
    esac
    if [[ ${cur} == -* ]]; then
        COMPREPLY=( $(compgen -W "${flags}" -- "${cur}") )
    fi
}

complete -o default -F _purr_completions purr
complete -o default -F _purr_slurm_completions sbatch srun salloc squeue sinfo scancel scontrol sacct sacctmgr sattach sbcast scrontab sdebug sdiag sprio sreport sshare sstat strigger
"#;

const ZSH_SCRIPT: &str = r#"#compdef purr sbatch srun salloc squeue sinfo scancel scontrol sacct sacctmgr sattach sbcast scrontab sdebug sdiag sprio sreport sshare sstat strigger

_purr() {
    local service="${words[1]:t}"
    if [[ "${service}" != "purr" ]]; then
        _arguments -s \
            '--help[Print help]' \
            '--version[Print version]' \
            '--purr-json[Emit structured JSON v1]' \
            '-M+[Target cluster(s)]:cluster:' \
            '-p+[Partition]:partition:' \
            '-A+[Account]:account:' \
            '-q+[QOS]:qos:' \
            '-J+[Job name]:name:' \
            '-N+[Node count]:nodes:' \
            '-n+[Task count]:tasks:' \
            '-c+[CPUs per task]:cpus:' \
            '--mem=[Memory limit]:memory:' \
            '-t+[Time limit]:duration:' \
            '--gres=[Generic resources]:gres:' \
            '*:file:_files'
        return
    fi

    local -a subcommands
    subcommands=(
        'run:Run a command with explicit CPU, memory, time and GPU resources'
        'batch:Submit a background batch job and print its ID'
        'group:Submit heterogeneous batch components atomically'
        'image:Verify and distribute container image layers'
        'service:Supervise and scale elastic worker replicas'
        'shell:Open a shell or run a command inside a running job'
        'sdebug:Open an interactive debug shell alongside a live rank'
        'rerun:Resubmit or inspect a prior job specification'
        'outcome:Record or inspect structured job outcomes'
        'artifact:Publish or fetch immutable job artifacts'
        'sweep:Pull array indices or sweep parameters inside an allocation'
        'pool:Dispatch short requests across pre-warmed workers'
        'progress:Report completed training or simulation steps'
        'yield:Checkpoint and yield resources gracefully'
        'checkpoint:Confirm a saved checkpoint for the current attempt'
        'queue:Show running and waiting jobs'
        'why:Explain why a job is waiting or how it finished'
        'logs:Read or follow job output streams'
        'wait:Wait for jobs to complete'
        'status:Print full JSON status for a job'
        'cancel:Cancel jobs'
        'undo:Restore recently cancelled jobs'
        'history:Show recent job history'
        'top:Interactive cluster, node, GPU and HA dashboard'
        'stacks:Inspect process stacks of a running job'
        'gpus:Show GPU ownership, utilization and lending'
        'fit:Compare requested resources against actual consumption'
        'events:Stream cluster lifecycle events as JSON lines'
        'replay:Simulate alternative configurations on historical traces'
        'agent:Manage agent resource scopes and structured one-call runs'
        'federation:Submit, list or cancel jobs across federated clusters'
        'off:Drain or reserve this machine for local interactive use'
        'on:Return this machine to cluster service'
        'daemon:Run combined controller and node daemon (Linux)'
        'ctld:Run controller daemon only (Linux)'
        'noded:Run compute node daemon only (Linux)'
        'login:Run client proxy to a remote cluster controller'
        'doctor:Inspect host, config, command links and controller readiness'
        'init:Generate starter slurm.conf and purr.conf templates'
        'check:Validate slurm.conf and purr.conf settings'
        'import-slurm:Import historical Slurm sacct records into purr store (Linux)'
        'plugin:Test a configured site or SPANK plugin offline'
        'rest:Run Slurm-compatible REST and HTTPS service (Linux)'
        'adopt:Attach an SSH session to a running job cgroup (Linux)'
        'hardware:Print detected CPU, topology and GPU hardware'
        'keygen:Generate a 32-byte cluster or peer key'
        'links:Create Slurm command symlinks in a directory'
        'completions:Print shell completions for bash, zsh or fish'
        'version:Print purr version'
        'help:Print command overview'
    )

    if (( CURRENT == 2 )); then
        _describe -t commands 'purr command' subcommands
        return
    fi

    if [[ "${words[2]}" == "completions" ]]; then
        _values 'shell' bash zsh fish powershell
        return
    fi

    _arguments -s \
        '--help[Print help]' \
        '--cpus=[CPU threads]:cpus:' \
        '--mem=[Memory size]:mem:' \
        '--time=[Wall-clock duration]:duration:' \
        '--gpus=[GPU count]:gpus:' \
        '--shards=[GPU shard count]:shards:' \
        '--name=[Job name]:name:' \
        '--partition=[Partition]:partition:' \
        '*:file:_files'
}

_purr "$@"
"#;

const FISH_SCRIPT: &str = r#"complete -c purr -n "__fish_use_subcommand" -l json -d "Emit versioned JSON output"
complete -c purr -n "__fish_use_subcommand" -s h -l help -d "Print command overview"
complete -c purr -n "__fish_use_subcommand" -s V -l version -d "Print version"

complete -c purr -n "__fish_use_subcommand" -f -a "run" -d "Run a job synchronously with explicit resources"
complete -c purr -n "__fish_use_subcommand" -f -a "batch" -d "Submit a background batch job"
complete -c purr -n "__fish_use_subcommand" -f -a "group" -d "Submit heterogeneous batch components"
complete -c purr -n "__fish_use_subcommand" -f -a "image" -d "Verify and distribute container image layers"
complete -c purr -n "__fish_use_subcommand" -f -a "service" -d "Supervise elastic worker replicas"
complete -c purr -n "__fish_use_subcommand" -f -a "shell" -d "Open a shell inside a running job"
complete -c purr -n "__fish_use_subcommand" -f -a "sdebug" -d "Attach debug shell alongside a live rank"
complete -c purr -n "__fish_use_subcommand" -f -a "rerun" -d "Resubmit or inspect a prior job"
complete -c purr -n "__fish_use_subcommand" -f -a "outcome" -d "Record or inspect job outcomes"
complete -c purr -n "__fish_use_subcommand" -f -a "artifact" -d "Publish or fetch immutable artifacts"
complete -c purr -n "__fish_use_subcommand" -f -a "sweep" -d "Pull parameter sweeps inside an allocation"
complete -c purr -n "__fish_use_subcommand" -f -a "pool" -d "Run short tasks in pre-warmed workers"
complete -c purr -n "__fish_use_subcommand" -f -a "progress" -d "Report completed steps from a job"
complete -c purr -n "__fish_use_subcommand" -f -a "yield" -d "Ask a job to checkpoint and yield resources"
complete -c purr -n "__fish_use_subcommand" -f -a "checkpoint" -d "Confirm a saved checkpoint"
complete -c purr -n "__fish_use_subcommand" -f -a "queue" -d "List running and pending jobs"
complete -c purr -n "__fish_use_subcommand" -f -a "why" -d "Explain why a job waits or how it ended"
complete -c purr -n "__fish_use_subcommand" -f -a "logs" -d "Read or follow job logs"
complete -c purr -n "__fish_use_subcommand" -f -a "wait" -d "Wait for jobs to finish"
complete -c purr -n "__fish_use_subcommand" -f -a "status" -d "Show full JSON status for a job"
complete -c purr -n "__fish_use_subcommand" -f -a "cancel" -d "Cancel jobs"
complete -c purr -n "__fish_use_subcommand" -f -a "undo" -d "Restore recently cancelled jobs"
complete -c purr -n "__fish_use_subcommand" -f -a "history" -d "Show recent completed jobs"
complete -c purr -n "__fish_use_subcommand" -f -a "top" -d "Live cluster, GPU and HA dashboard"
complete -c purr -n "__fish_use_subcommand" -f -a "stacks" -d "Show process stacks of a running job"
complete -c purr -n "__fish_use_subcommand" -f -a "gpus" -d "Show GPU allocation and idle lending"
complete -c purr -n "__fish_use_subcommand" -f -a "fit" -d "Compare requested vs measured resources"
complete -c purr -n "__fish_use_subcommand" -f -a "events" -d "Stream cluster events as JSON lines"
complete -c purr -n "__fish_use_subcommand" -f -a "replay" -d "Replay job history under another configuration"
complete -c purr -n "__fish_use_subcommand" -f -a "agent" -d "Manage agent budgets, scopes and JSON calls"
complete -c purr -n "__fish_use_subcommand" -f -a "federation" -d "Operate across federated clusters"
complete -c purr -n "__fish_use_subcommand" -f -a "off" -d "Take this host out of cluster service"
complete -c purr -n "__fish_use_subcommand" -f -a "on" -d "Return this host to cluster service"
complete -c purr -n "__fish_use_subcommand" -f -a "daemon" -d "Run controller and node daemon (Linux)"
complete -c purr -n "__fish_use_subcommand" -f -a "ctld" -d "Run controller daemon (Linux)"
complete -c purr -n "__fish_use_subcommand" -f -a "noded" -d "Run compute node daemon (Linux)"
complete -c purr -n "__fish_use_subcommand" -f -a "login" -d "Run client login proxy"
complete -c purr -n "__fish_use_subcommand" -f -a "doctor" -d "Inspect host, config, links and controller readiness"
complete -c purr -n "__fish_use_subcommand" -f -a "init" -d "Generate starter slurm.conf and purr.conf templates"
complete -c purr -n "__fish_use_subcommand" -f -a "check" -d "Validate slurm.conf and purr.conf"
complete -c purr -n "__fish_use_subcommand" -f -a "import-slurm" -d "Import historical Slurm sacct records into purr store (Linux)"
complete -c purr -n "__fish_use_subcommand" -f -a "plugin" -d "Test site or SPANK plugins offline"
complete -c purr -n "__fish_use_subcommand" -f -a "rest" -d "Run Slurm REST and HTTPS service (Linux)"
complete -c purr -n "__fish_use_subcommand" -f -a "adopt" -d "Adopt SSH login into a running job (Linux)"
complete -c purr -n "__fish_use_subcommand" -f -a "hardware" -d "Describe local CPU and GPU hardware"
complete -c purr -n "__fish_use_subcommand" -f -a "keygen" -d "Write a new cluster key"
complete -c purr -n "__fish_use_subcommand" -f -a "links" -d "Create Slurm command links in a directory"
complete -c purr -n "__fish_use_subcommand" -f -a "completions" -d "Generate bash, zsh or fish completions"
complete -c purr -n "__fish_use_subcommand" -f -a "version" -d "Print version"
complete -c purr -n "__fish_use_subcommand" -f -a "help" -d "Print command overview"

complete -c purr -n "__fish_seen_subcommand_from completions" -f -a "bash zsh fish powershell"

for cmd in sbatch srun salloc squeue sinfo scancel scontrol sacct sacctmgr sattach sbcast scrontab sdebug sdiag sprio sreport sshare sstat strigger
    complete -c $cmd -l help -d "Print help"
    complete -c $cmd -l version -d "Print version"
    complete -c $cmd -l purr-json -d "Emit structured JSON v1"
    complete -c $cmd -s M -l clusters -r -d "Target cluster(s)"
end
"#;

const POWERSHELL_SCRIPT: &str = r#"Register-ArgumentCompleter -Native -CommandName purr,purr.exe -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)
    $subcommands = @(
        'run','batch','group','image','service','shell','sdebug','rerun','outcome','artifact',
        'sweep','pool','progress','yield','checkpoint','queue','why','logs','wait','status',
        'cancel','undo','history','top','stacks','gpus','fit','events','replay','agent',
        'federation','off','on','daemon','ctld','noded','login','doctor','init','check',
        'import-slurm','plugin','rest','adopt','hardware','keygen','links','completions','version','help'
    )
    $elements = $commandAst.CommandElements
    if ($elements.Count -le 2 -and -not $wordToComplete.StartsWith('-')) {
        $subcommands | Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object {
            [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
        }
        return
    }
    if ($elements.Count -ge 2 -and $elements[1].Extent.Text -eq 'completions') {
        @('bash','zsh','fish','powershell') | Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object {
            [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
        }
        return
    }
    @('--json','--help','--version','--cpus','--mem','--time','--gpus','--shards','--name','--partition') |
        Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object {
            [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_)
        }
}
"#;

/// Returns the completion script for `shell` (`bash`, `zsh`, `fish`, or `powershell`).
#[must_use]
pub fn script(shell: &str) -> Option<&'static str> {
    match shell {
        "bash" => Some(BASH_SCRIPT),
        "zsh" => Some(ZSH_SCRIPT),
        "fish" => Some(FISH_SCRIPT),
        "powershell" | "pwsh" => Some(POWERSHELL_SCRIPT),
        _ => None,
    }
}

/// Entry point for `purr completions`.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        emit(HELP);
        return 0;
    }
    let [shell] = args else {
        eprint!(
            "purr: error: completions expects one shell: bash, zsh, fish or powershell\n{HELP}"
        );
        return 1;
    };
    let Some(body) = script(shell) else {
        eprintln!(
            "purr: error: unknown shell \"{shell}\" (expected bash, zsh, fish or powershell)\n\
             Try \"purr completions --help\" for usage"
        );
        return 1;
    };
    emit(body);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_nonempty_completions_for_bash_zsh_fish_and_powershell() {
        for (shell, marker) in [
            ("bash", "complete -o default -F _purr_completions purr"),
            ("zsh", "#compdef purr sbatch srun"),
            ("fish", "complete -c purr -n \"__fish_use_subcommand\""),
            (
                "powershell",
                "Register-ArgumentCompleter -Native -CommandName purr",
            ),
        ] {
            let text = script(shell);
            assert!(text.is_some(), "missing script for {shell}");
            let body = text.unwrap_or_default();
            assert!(body.contains(marker), "{shell} script missing {marker}");
            assert!(body.contains("doctor"), "{shell} script missing doctor");
            assert!(body.contains("init"), "{shell} script missing init");
        }
        assert!(script("csh").is_none());
    }

    #[test]
    fn cli_entry_handles_help_and_rejects_invalid_args() {
        assert_eq!(run(&["--help".to_owned()]), 0);
        assert_eq!(run(&[]), 1);
        assert_eq!(run(&["bash".to_owned(), "zsh".to_owned()]), 1);
        assert_eq!(run(&["tcsh".to_owned()]), 1);
    }
}
