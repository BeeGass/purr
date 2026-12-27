//! What the options of `srun` and `sbatch` ask of the controller, and what is warned about.

use purr_core::msg::{ApiError, ErrorCode, Reply};

use crate::{Running, Site, script};

/// What `srun` says before a submission that is then refused.
fn said_on_submission(site: &Site, args: &[&str]) -> String {
    let srun = Running::quiet(site.command("srun", args));
    let mut ctl = site.controller();
    ctl.submission();
    ctl.reply(Reply::Refused(ApiError::from(ErrorCode::NodeConfig)));
    let done = srun.finish();
    let refusal = "srun: error: Unable to allocate resources: Requested node configuration is \
                   not available\n";
    assert_eq!(done.code, 1);
    let said = done.err.strip_suffix(refusal);
    said.unwrap_or_else(|| panic!("{}", done.err)).to_owned()
}

fn only_options_that_lose_something_are_reported() {
    let site = Site::new();
    let anyway = [
        "--mpi=none",
        "--cpu-bind=verbose,none",
        "--distribution=block:cyclic",
        "--hint=multithread",
        "--qos=normal",
        "--use-min-nodes",
        "--mail-type=NONE",
        "--mail-user=someone",
        "--oom-kill-step=0",
        "--threads=8",
        "true",
    ];
    assert_eq!(said_on_submission(&site, &anyway), "");
    let lost = [
        "--distribution=cyclic",
        "--hint=memory_bound",
        "--qos=high",
        "--mail-type=END",
        "--oom-kill-step",
        "true",
    ];
    let said = "srun: warning: ignoring --distribution, --hint, --mail-type, --oom-kill-step: \
                no effect with purr\nsrun: warning: ignoring --qos: no effect with purr\n";
    assert_eq!(said_on_submission(&site, &lost), said);
}

fn a_reservation_is_asked_for_by_name() {
    let site = Site::new();
    for (command, args, variable, expected) in [
        (
            "sbatch",
            &["--reservation=course", "--wrap=true"][..],
            "SBATCH_RESERVATION",
            "course",
        ),
        (
            "sbatch",
            &["--wrap=true"][..],
            "SBATCH_RESERVATION",
            "theirs",
        ),
        (
            "sbatch",
            &["--reservation=", "--wrap=true"][..],
            "SBATCH_RESERVATION",
            "",
        ),
        ("srun", &["true"][..], "SLURM_RESERVATION", "theirs"),
    ] {
        let mut command = site.command(command, args);
        command.env(variable, "theirs");
        let running = Running::quiet(command);
        let mut ctl = site.controller();
        let (spec, ..) = ctl.submission();
        let asked = spec.res.reservation.unwrap_or_default();
        assert_eq!(asked, expected, "{args:?}");
        ctl.reply(Reply::Refused(ApiError::from(ErrorCode::Reservation)));
        let done = running.finish();
        assert_eq!(done.code, 1);
        assert!(
            done.err.contains("Requested reservation is invalid"),
            "{}",
            done.err
        );
    }
}

fn srun_passes_the_binding_on_to_the_node() {
    let site = Site::new();
    // What was typed wins over the variable of the job around it.
    for (args, expected) in [
        (&["--cpu-bind=Verbose,CORES", "true"][..], "verbose,cores"),
        (&["true"][..], "threads"),
        (
            &["--cpu-bind", "quiet,map_cpu:0*2,0x3", "true"][..],
            "quiet,map_cpu:0*2,0x3",
        ),
    ] {
        let mut command = site.command("srun", args);
        command.env("SLURM_CPU_BIND", "threads");
        let srun = Running::quiet(command);
        let mut ctl = site.controller();
        let (_, _, env, _) = ctl.submission();
        let wanted = format!("SLURM_CPU_BIND={expected}");
        let set: Vec<_> = env
            .iter()
            .filter(|v| v.starts_with("SLURM_CPU_BIND="))
            .collect();
        assert_eq!(set, [&wanted]);
        ctl.reply(Reply::Refused(ApiError::from(ErrorCode::NodeConfig)));
        assert_eq!(srun.finish().code, 1);
    }
    // What a node cannot do is refused by name before anything is sent.
    for (value, said) in [
        (
            "sockets",
            "srun: error: --cpu-bind=sockets is not supported by purr\n",
        ),
        (
            "v,map_ldom:0,1",
            "srun: error: --cpu-bind=map_ldom is not supported by purr\n",
        ),
        (
            "boards",
            "srun: error: unrecognized --cpu-bind argument \"boards\"\n\
             srun: fatal: Failed to parse --cpu-bind= values.\n",
        ),
        (
            "mask_cpu:",
            "srun: error: missing list for \"--cpu-bind=mask_cpu:<list>\"\n\
             srun: fatal: Failed to parse --cpu-bind= values.\n",
        ),
        (
            "mask_cpu:0x3,0",
            "srun: error: Failed to validate number: 0\n\
             srun: fatal: Failed to parse --cpu-bind= values.\n",
        ),
        (
            "map_cpu:1,a",
            "srun: error: Failed to validate number: a\n\
             srun: fatal: Failed to parse --cpu-bind= values.\n",
        ),
    ] {
        let option = format!("--cpu-bind={value}");
        let done = Running::quiet(site.command("srun", &[&option, "true"])).finish();
        assert_eq!((done.code, done.err.as_str()), (1, said), "{value}");
    }
}

/// Everything a wrapper around the two commands passes: none of it may be refused or
/// remarked on.
fn the_options_of_a_job_wrapper_are_all_understood() {
    let site = Site::new();
    std::fs::create_dir(site.path().join("logs")).unwrap();
    for accelerator in ["--gpus=1", "--gres=shard:8"] {
        let flags = [
            "--partition=main",
            "--ntasks=1",
            "--cpus-per-task=8",
            "--mem=16384M",
            "--time=60",
            "--job-name=train",
            accelerator,
            "--begin=now+2hours",
            "--dependency=afterok:5",
        ];
        let batch = [
            "--kill-on-invalid-dep=yes",
            "--parsable",
            "--output=logs/%j.out",
            "--error=logs/%j.out",
            "--wrap=python train.py",
        ];
        assert_eq!(warnings_of(&site, &[&flags[..], &batch].concat()), "");
        let run = ["--kill-on-bad-exit=1", "--", "python", "train.py"];
        let said = said_on_submission(&site, &[&flags[..], &run].concat());
        assert_eq!(said, "");
    }
}

/// What `sbatch` says while it submits a job.
fn warnings_of(site: &Site, args: &[&str]) -> String {
    let sbatch = Running::quiet(site.command("sbatch", args));
    let mut ctl = site.controller();
    ctl.submitted(1);
    let done = sbatch.finish();
    assert_eq!(done.code, 0, "{args:?}: {}", done.err);
    done.err
}

fn jobs_that_look_dead_on_arrival_are_warned_about() {
    let site = Site::new();
    let dir = site.path().display().to_string();
    std::fs::create_dir(site.path().join("there")).unwrap();
    script(&site, "job.sh", "#!/nonexistent/sh\n");
    let gone = "sbatch: warning: /nonexistent/d does not exist here; the job cannot start in it\n";
    let args = ["-D", "/nonexistent/d", "-o", "relative/out", "--wrap=true"];
    assert_eq!(warnings_of(&site, &args), gone);
    let args = ["-o", "there/%j.out", "-e", "no/%x/%%/e", "--wrap=true"];
    let said = format!(
        "sbatch: warning: {dir}/no/wrap/% does not exist here; the job cannot write its output \
         there\n"
    );
    assert_eq!(warnings_of(&site, &args), said);
    let uid = rustix::process::getuid().as_raw();
    let user = purr_sys::user::by_uid(uid).unwrap().name;
    let said = format!(
        "sbatch: warning: {dir}/no/{user} does not exist here; the job cannot write its output \
         there\n"
    );
    assert_eq!(warnings_of(&site, &["-o", "no/%u/o", "--wrap=true"]), said);
    // Which directory that will be is not known yet.
    assert_eq!(warnings_of(&site, &["-o", "no/%j/out", "--wrap=true"]), "");
    let said = "sbatch: warning: /nonexistent/sh does not exist here; the job cannot run it\n";
    assert_eq!(warnings_of(&site, &["job.sh"]), said);
    assert_eq!(warnings_of(&site, &["-Q", "job.sh"]), "");

    std::fs::write(site.path().join("plain"), "").unwrap();
    for (command, name, why) in [
        ("./plain", "plain", "is not executable"),
        ("plain", "plain", "is not executable"),
        ("./absent", "absent", "does not exist"),
    ] {
        let said = format!("srun: warning: {dir}/{name} {why} here; the job cannot run it\n");
        assert_eq!(said_on_submission(&site, &[command]), said);
    }
}

tests![
    only_options_that_lose_something_are_reported,
    srun_passes_the_binding_on_to_the_node,
    a_reservation_is_asked_for_by_name,
    jobs_that_look_dead_on_arrival_are_warned_about,
    the_options_of_a_job_wrapper_are_all_understood,
];
