use std::sync::Arc;

use purr_core::ids::JobId;
use purr_core::job::{ArrayTask, JobState, Machine};
use purr_core::msg::JobSel;
use purr_core::spec::{DepTerm, Dependency};
use purr_core::time::Time;

use super::saved::Saved;
use super::{again, chosen, show};
use crate::facts::fixture::{NOW, job};

fn saved() -> Saved {
    let mut old = job(12, JobState::Completed);
    let spec = Arc::make_mut(&mut old.spec);
    spec.labels = vec![
        ("commit".into(), "9f2c".into()),
        ("rerun".into(), "3".into()),
    ];
    Saved {
        job: JobId(12),
        task: None,
        user: "alice".into(),
        submitted: Time::from_secs(NOW - 600),
        started: Some(Time::from_secs(NOW - 500)),
        ended: Some(Time::from_secs(NOW - 100)),
        state: "COMPLETED".into(),
        nodes: vec!["n1".into()],
        held: "cpu=4,mem=8G,node=1".into(),
        machines: vec![Machine {
            cpu: "Some CPU".into(),
            gpus: vec!["A GPU".into()],
            driver: "570.1".into(),
            kernel: "6.17".into(),
        }],
        spec: (*old.spec).clone(),
        script: b"#!/bin/sh\necho hi \x1b[2J\n".to_vec(),
        env: b"HOME=/home/alice\0TOKEN=a\x07b\0".to_vec(),
    }
}

#[test]
fn what_is_saved_is_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("train.bundle");
    saved().write(&file).unwrap();
    let (read, digest) = Saved::read(&file, true, None).unwrap();
    assert!(Saved::read(&file, true, Some(&digest)).is_ok());
    assert!(Saved::read(&file, true, Some(&"0".repeat(64))).is_err());
    assert_eq!(read.encode().unwrap(), saved().encode().unwrap());
    // Only its owner may read it, and nothing is written over.
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
    assert!(saved().write(&file).is_err());
}

#[test]
fn what_is_not_a_saved_job_says_so() {
    let why = |bytes: &[u8]| Saved::decode(bytes).map(|_| ()).unwrap_err();
    assert_eq!(why(b"#!/bin/sh\n"), "it is not a saved job");
    assert_eq!(
        why(b"purr bundle 6\nxyz"),
        "it was saved by a later version of purr"
    );
    assert_eq!(why(b"purr bundle 1\n\xff\xff"), "it is damaged");
}

#[test]
fn the_job_again_is_as_it_was_but_for_what_was_about_then() {
    let mut old = saved();
    old.spec.dependency = Some(Dependency {
        terms: vec![DepTerm::AfterOk(JobId(9).into())],
        all: true,
    });
    old.spec.key = Some("k".into());
    old.spec.tied = true;
    let (spec, left) = again(&old, "purr rerun 12".into());
    assert_eq!(left, ["--dependency", "--key"]);
    assert_eq!((spec.dependency, spec.key, spec.tied), (None, None, false));
    assert_eq!(spec.res, old.spec.res);
    let labels: Vec<(&str, &str)> = spec.labels.iter().map(|l| (&*l.0, &*l.1)).collect();
    assert_eq!(labels, [("commit", "9f2c"), ("rerun", "12")]);
    assert_eq!(spec.submit_line, "purr rerun 12");
    // One task of an array is that task alone.
    old.task = Some(3);
    let (spec, _) = again(&old, String::new());
    let tasks = spec.array.and_then(|a| a.tasks(10));
    assert_eq!(tasks, Some(vec![3]));
}

#[test]
fn an_id_means_a_job_a_task_or_a_whole_array() {
    let task = |id: u32, task: u32| {
        let mut job = job(id, JobState::Completed);
        job.array = Some(ArrayTask {
            base: JobId(4),
            task,
        });
        Arc::new(job)
    };
    let array = [task(5, 1), task(4, 0)];
    let picked = |sel: &JobSel, jobs: &[Arc<_>]| chosen(jobs, sel).map(|(j, t)| (j.id.0, t));
    assert_eq!(picked(&JobSel::job(JobId(4)), &array), Some((4, None)));
    assert_eq!(
        picked(&JobSel::job(JobId(5)), &array[..1]),
        Some((5, Some(1)))
    );
    let third = purr_conf::grammar::job_sel("4_1").unwrap();
    assert_eq!(picked(&third, &array[..1]), Some((5, Some(1))));
    let single = [Arc::new(job(7, JobState::Completed))];
    assert_eq!(picked(&JobSel::job(JobId(7)), &single), Some((7, None)));
    assert_eq!(picked(&JobSel::job(JobId(7)), &[]), None);
}

#[test]
fn showing_it_says_what_it_was_made_of_and_moves_no_cursor() {
    let said = show::words(&saved());
    for part in [
        "job 12 (train) of alice: COMPLETED\n",
        "command     sbatch -c4 --mem=8G train.sh\n",
        "commit      9f2c\n",
        "held        cpu=4,mem=8G,node=1\n",
        "hardware    Some CPU, A GPU, driver 570.1, kernel 6.17\n",
        "environment (2 variables)\n  HOME=/home/alice\n  TOKEN=<redacted>\n",
        "script (23 bytes)\n#!/bin/sh\necho hi ?[2J\n",
    ] {
        assert!(said.contains(part), "{part:?} in {said}");
    }
}

/// Files that people saved must be read for ever: this one is of the first layout. A change to
/// the stored records that breaks it needs a new number in the header and a reader for the old.
#[test]
fn a_job_saved_in_the_first_layout_is_still_read() {
    let old = Saved::decode(include_bytes!("fixture-v1.bundle")).unwrap();
    assert_eq!((old.job, old.spec.name.as_str()), (JobId(12), "train"));
    assert_eq!(old.spec.res.cpus_per_task, Some(4));
    assert_eq!(old.machines[0].driver, "570.1");
    assert!(old.script.starts_with(b"#!/bin/sh\n"));
    assert_eq!(old.env, b"HOME=/home/alice\0TOKEN=a\x07b\0");
    let mut upgraded = old.encode().unwrap();
    let second = Saved::decode(include_bytes!("fixture-v2.bundle")).unwrap();
    assert_eq!(second.spec, old.spec);
    assert_eq!(second.script, old.script);
    assert_eq!(second.env, old.env);
    assert!(upgraded.starts_with(b"purr bundle 5\n"));
    let body = purr_core::format::reply_as(4, || postcard::to_stdvec(&old)).unwrap();
    let mut third = b"purr bundle 3\n".to_vec();
    third.extend(&body);
    assert_eq!(Saved::decode(&third).unwrap(), old);
    let mut fourth = b"purr bundle 4\n".to_vec();
    fourth.extend(purr_net::bundle::digest(&body).as_bytes());
    fourth.extend(body);
    // Saved by the independent layout-4 writer from fixture-v1.bundle.
    assert_eq!(fourth.len(), 403);
    assert_eq!(
        purr_net::bundle::digest(&fourth),
        "499059c408cdd2ac7566ddb8560ed075f25ddd442586378e2cd5fda8c9510a9f"
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("old.bundle");
    std::fs::write(&file, &fourth).unwrap();
    assert_eq!(Saved::read(&file, true, None).unwrap().0, old);
    *fourth.last_mut().unwrap() ^= 1;
    assert_eq!(
        Saved::decode(&fourth).unwrap_err(),
        "bundle digest mismatch"
    );
    std::fs::write(&file, &third).unwrap();
    assert!(Saved::read(&file, true, None).is_err());
    let expected = purr_net::bundle::digest(&third);
    assert_eq!(Saved::read(&file, true, Some(&expected)).unwrap().0, old);
    let mut damaged = upgraded.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(Saved::decode(&damaged).is_err());
    assert_eq!(Saved::decode(&upgraded).unwrap(), old);
    upgraded.push(0);
    assert!(Saved::decode(&upgraded).is_err());
}

#[test]
fn v5_saved_job_preserves_nested_options_and_following_script_and_environment() {
    use purr_core::specialization::Request;
    let mut job = saved();
    job.spec.res.set_extras(|e| {
        e.cpus_per_gpu = Some(3);
        e.require_tenant = Some("research".into());
        e.specialization = Some(Request::Threads(1));
    });
    job.spec.mail = purr_core::mail::Plan::parse(Some("END"), Some("owner@site.invalid")).unwrap();
    job.spec.oci = purr_core::oci::Bundle::parse(Some("/images/job"), Some("trial")).unwrap();
    job.spec.race_join = Some(Box::new(purr_core::scope::Join {
        path: "experiments".into(),
        opened: Time(788),
        rule: purr_core::scope::Race::FirstSuccess,
    }));
    let mut bytes = job.encode().unwrap();
    assert_eq!(Saved::decode(&bytes).unwrap(), job);
    bytes[b"purr bundle ".len()] = b'4';
    assert_eq!(Saved::decode(&bytes).unwrap_err(), "bundle digest mismatch");
}
