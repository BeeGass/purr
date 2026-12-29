use std::cell::RefCell;

use super::*;

/// Daemons that say what the test wants them to.
#[derive(Default)]
struct Fake {
    jobs: Vec<Resident>,
    /// Which job a node names as the source, by node; `""` for this one.
    holders: Vec<(&'static str, u32)>,
    /// Jobs that take nothing in.
    closed: Vec<u32>,
    silent: bool,
    taken: RefCell<Vec<(u32, u32)>>,
    asked: RefCell<Vec<String>>,
}

impl Daemons for Fake {
    fn ask(&self, node: Option<&str>, knock: Knock) -> Result<FromStep, String> {
        if self.silent {
            return Err("no answer".to_owned());
        }
        Ok(match knock {
            Knock::Residents(_) => FromStep::Residents(self.jobs.clone()),
            Knock::Holder { .. } => {
                let node = node.unwrap_or_default();
                self.asked.borrow_mut().push(node.to_owned());
                let found = self.holders.iter().find(|h| h.0 == node);
                FromStep::Holder(found.map(|h| JobId(h.1)))
            }
            Knock::Adopt { job, pid } => {
                if self.closed.contains(&job.0) {
                    FromStep::Refused("closed".to_owned())
                } else {
                    self.taken.borrow_mut().push((job.0, pid));
                    FromStep::Adopted
                }
            }
            other => panic!("{other:?}"),
        })
    }
}

fn job(id: u32, came: i64, nodes: &[(&str, &str)]) -> Resident {
    let owned = |n: &(&str, &str)| (n.0.to_owned(), n.1.to_owned());
    Resident {
        job: JobId(id),
        came,
        nodes: nodes.iter().map(owned).collect(),
    }
}

/// A login of an ordinary user, from `from` if the test says so.
fn login(from: Option<&str>) -> Login {
    let user = User {
        name: "alice".to_owned(),
        gecos: String::new(),
        uid: 4_000_001,
        gid: 4_000_001,
        home: String::new(),
        shell: String::new(),
    };
    let ends = from.map(|from| {
        let from = format!("{from}:50000").parse().unwrap();
        (from, "10.0.0.1:22".parse().unwrap())
    });
    Login {
        user,
        pid: 77,
        ends,
    }
}

fn options(line: &str) -> Options {
    let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    read(&args).unwrap()
}

fn taken(line: &str, daemons: &Fake, from: Option<&str>) -> (bool, Vec<(u32, u32)>) {
    let verdict = decide(&options(line), &login(from), daemons);
    let let_in = matches!(verdict, Verdict::Let(_));
    (let_in, daemons.taken.borrow_mut().split_off(0))
}

#[test]
fn the_options_of_the_module_are_read() {
    let all = options(
        "action_no_jobs=ignore action_unknown=deny action_adopt_failure=deny \
         action_generic_failure=deny service=* allow=a,@b warn_only run_dir=/x pid=4 \
         disable_x11=1 log_level=debug join_container=false nodename=n1",
    );
    assert_eq!(
        all,
        Options {
            refuse_without_job: false,
            unknown: Unknown::Deny,
            refuse_unadopted: true,
            refuse_on_failure: true,
            service: "*".to_owned(),
            allowed: vec!["a".to_owned(), "@b".to_owned()],
            warn_only: true,
            run_dir: "/x".into(),
            pid: Some(4),
        }
    );
    assert_eq!(options(""), Options::default());
    for wrong in [
        "action_no_jobs=allow",
        "action_unknown",
        "action_adopt_failure=ignore",
        "action_generic_failure=no",
        "pid=x",
        "frob=1",
    ] {
        assert!(read(&[wrong.to_owned()]).is_err(), "{wrong}");
    }
}

#[test]
fn who_has_a_job_is_let_in_and_becomes_part_of_it() {
    let one = Fake {
        jobs: vec![job(5, 10, &[])],
        ..Fake::default()
    };
    assert_eq!(taken("", &one, None), (true, vec![(5, 77)]));
    assert!(one.asked.borrow().is_empty(), "one job needs no search");

    let none = Fake::default();
    assert_eq!(taken("", &none, None), (false, vec![]));
    assert_eq!(taken("action_no_jobs=ignore", &none, None), (true, vec![]));
    assert_eq!(taken("allow=bob,alice", &none, None), (true, vec![]));
    assert_eq!(taken("allow=bob", &none, None), (false, vec![]));

    let mut root = login(None);
    root.user.uid = 0;
    let verdict = decide(&Options::default(), &root, &none);
    assert!(matches!(verdict, Verdict::Let(_)));
}

#[test]
fn of_several_jobs_the_one_the_login_comes_from_is_taken() {
    let jobs = || {
        vec![
            job(5, 10, &[("n1", "10.0.0.1"), ("n2", "10.0.0.2")]),
            job(6, 20, &[("n1", "10.0.0.1")]),
            job(7, 20, &[("n1", "10.0.0.1"), ("n3", "10.0.0.3")]),
            job(8, 30, &[("n1", "10.0.0.1"), ("n3", "10.0.0.3")]),
        ]
    };
    // Unknown where it comes from: the newest, and of two of one time the greater.
    let fake = Fake {
        jobs: jobs()[..3].to_vec(),
        ..Fake::default()
    };
    assert_eq!(taken("", &fake, None), (true, vec![(7, 77)]));
    assert_eq!(taken("", &fake, Some("192.168.9.9")), (true, vec![(7, 77)]));
    assert_eq!(taken("action_unknown=allow", &fake, None), (true, vec![]));
    assert_eq!(taken("action_unknown=deny", &fake, None), (false, vec![]));

    // From this host: the node daemon here knows.
    let fake = Fake {
        jobs: jobs(),
        holders: vec![("", 5)],
        ..Fake::default()
    };
    assert_eq!(taken("", &fake, Some("127.0.0.1")), (true, vec![(5, 77)]));
    assert_eq!(taken("", &fake, Some("10.0.0.1")), (true, vec![(5, 77)]));
    // From another node: that one's daemon does.
    let fake = Fake {
        jobs: jobs(),
        holders: vec![("n3", 7)],
        ..Fake::default()
    };
    assert_eq!(taken("", &fake, Some("10.0.0.3")), (true, vec![(7, 77)]));
    assert_eq!(*fake.asked.borrow(), ["n3"]);
    // It does not know, but only one job has a node there.
    let fake = Fake {
        jobs: jobs(),
        ..Fake::default()
    };
    assert_eq!(taken("", &fake, Some("10.0.0.2")), (true, vec![(5, 77)]));
    // It does not know and two jobs are there: the newest of all.
    assert_eq!(taken("", &fake, Some("10.0.0.3")), (true, vec![(8, 77)]));
    // A job that is not one of this user's is not taken for a source.
    let fake = Fake {
        jobs: jobs()[..2].to_vec(),
        holders: vec![("", 99)],
        ..Fake::default()
    };
    assert_eq!(taken("", &fake, Some("127.0.0.1")), (true, vec![(6, 77)]));
}

#[test]
fn what_goes_wrong_is_handled_as_asked() {
    let jobs = || vec![job(5, 10, &[]), job(6, 20, &[])];
    let fake = Fake {
        jobs: jobs(),
        holders: vec![("", 5)],
        closed: vec![5],
        ..Fake::default()
    };
    // The job it comes from takes nothing: the newest does.
    assert_eq!(taken("", &fake, Some("127.0.0.1")), (true, vec![(6, 77)]));
    let fake = Fake {
        jobs: jobs(),
        closed: vec![5, 6],
        ..Fake::default()
    };
    assert_eq!(taken("", &fake, None), (true, vec![]));
    assert_eq!(
        taken("action_adopt_failure=deny", &fake, None),
        (false, vec![])
    );

    let silent = Fake {
        silent: true,
        ..Fake::default()
    };
    assert_eq!(taken("", &silent, None), (true, vec![]));
    assert_eq!(
        taken("action_generic_failure=deny", &silent, None),
        (false, vec![])
    );
}

#[test]
fn what_pam_says_twice_is_not_believed() {
    let set = |pairs: &[(&str, &str)]| {
        let owned = |p: &(&str, &str)| (p.0.into(), p.1.into());
        pairs
            .iter()
            .map(owned)
            .collect::<Vec<(OsString, OsString)>>()
    };
    let once = set(&[("PAM_USER", "alice"), ("HOME", "/x")]);
    assert_eq!(item(&once, "PAM_USER").unwrap(), "alice");
    assert_eq!(item(&once, "PAM_RHOST").unwrap(), "");
    let same = set(&[("PAM_USER", "alice"), ("PAM_USER", "alice")]);
    assert_eq!(item(&same, "PAM_USER").unwrap(), "alice");
    let two = set(&[("PAM_USER", "bob"), ("PAM_USER", "alice")]);
    assert!(item(&two, "PAM_USER").is_err());
}
