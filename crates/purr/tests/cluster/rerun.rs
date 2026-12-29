//! `sbatch --bundle` and `purr rerun`: a job long gone from memory, submitted again.

use std::os::unix::fs::PermissionsExt as _;

use crate::harness::{Cluster, Plan, can_run};

#[test]
fn a_bundled_job_can_be_submitted_again_long_after() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        conf: "MinJobAge=2\n".into(),
        ..Plan::default()
    });
    let script = "#!/bin/sh\necho $GREETING $1\n";
    std::fs::write(c.path("hello.sh"), script).unwrap();
    let submit = |c: &Cluster, extra: &[&str], greeting: &str, out: &str| {
        let args = [&["--parsable", "-o", out], extra, &["hello.sh", "word"]].concat();
        let mut command = c.command("sbatch", &args);
        command.env("GREETING", greeting);
        let said = c.finish(command, "").line();
        said.parse::<u32>().unwrap()
    };
    let kept = submit(&c, &["--bundle"], "hello", "first");
    // Another environment: what is kept is kept by content, for any record that names it.
    let lost = submit(&c, &[], "good day", "other");
    c.wait_state(kept, &["COMPLETED"]);
    c.wait_state(lost, &["COMPLETED"]);
    c.wait_file("first", "hello word");
    let gone = |c: &Cluster, job: u32| {
        let args = ["show", "job", &job.to_string()];
        c.run("scontrol", &args).code != 0
    };
    c.wait("the jobs leave memory", |c| gone(c, kept) && gone(c, lost));
    // Records and bundles are on disk, so a controller that starts again has them too.
    c.controller.as_ref().unwrap().crash();
    c.wait("the controller is back", |c| {
        c.run("scontrol", &["ping"]).out.contains("UP")
    });

    let id = kept.to_string();
    let shown = c.run("purr", &["rerun", "--show", &id]).ok();
    assert!(shown.contains("job "), "{shown}");
    assert!(shown.contains("  GREETING=hello\n"), "{shown}");
    assert!(shown.ends_with("#!/bin/sh\necho $GREETING $1\n"), "{shown}");
    c.run("purr", &["rerun", "--save", "saved", &id]).ok();
    let mode = std::fs::metadata(c.path("saved"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // Again from the record, and again from the file.
    for from in [id.as_str(), "saved"] {
        std::fs::remove_file(c.path("first")).unwrap();
        let said = c.run("purr", &["rerun", from]);
        let job = said.out.trim().strip_prefix("Submitted batch job ");
        let job: u32 = job.unwrap_or_else(|| panic!("{said:?}")).parse().unwrap();
        c.wait_state(job, &["COMPLETED"]);
        c.wait_file("first", "hello word");
        let labels = c.sacct(job, "JobName");
        assert_eq!(labels, "hello.sh");
    }
    let said = c.run("purr", &["rerun", &lost.to_string()]);
    assert_eq!(said.code, 1);
    assert!(said.err.contains("were not kept"), "{said:?}");
}
