//! The servers of the nodes of a step, with the hub between them as the client keeps it.

use proptest::prelude::*;
use purr_core::mpi::Hub;

use super::*;
use crate::mpi::proto::Serve;

fn setup(tasks: &[u32], node: u32) -> Setup {
    let mut first = 0;
    let nodes = tasks
        .iter()
        .zip(1..)
        .map(|(&count, i)| {
            let entry = (format!("n{i}"), first, count);
            first += count;
            entry
        })
        .collect();
    Setup {
        job: 5,
        step: 2,
        nodes,
        node,
        serve: Serve::Pmi,
    }
}

/// The servers of a step of nodes with these numbers of tasks.
struct Step {
    servers: Vec<Server>,
    hub: Hub,
    /// What each task was told since it was last asked, by node and task.
    said: BTreeMap<(u32, u32), Vec<u8>>,
    aborted: Vec<Up>,
}

impl Step {
    fn new(tasks: &[u32]) -> Self {
        let servers = (0..tasks.len() as u32)
            .map(|i| Server::new(&setup(tasks, i)))
            .collect();
        Self {
            servers,
            hub: Hub::default(),
            said: BTreeMap::new(),
            aborted: Vec::new(),
        }
    }

    fn deliver(&mut self, node: u32, acts: Vec<Act>) {
        for act in acts {
            match act {
                Act::Say(task, bytes) => {
                    let told = self.said.entry((node, task)).or_default();
                    told.extend_from_slice(&bytes);
                }
                Act::Up(Up::Abort { rank, code, why }) => {
                    self.aborted.push(Up::Abort { rank, code, why });
                }
                Act::Up(up) => {
                    for (to, down) in self.hub.hear(node, up) {
                        let mut acts = Vec::new();
                        self.servers[to as usize].down(down, &mut acts);
                        self.deliver(to, acts);
                    }
                }
            }
        }
    }

    /// Sends commands of one task, as they would come in bytes.
    fn send(&mut self, node: u32, task: u32, bytes: &[u8]) {
        let mut rest = bytes;
        while !rest.is_empty() {
            let (used, command) = wire::next(rest).unwrap().unwrap();
            rest = &rest[used..];
            let mut acts = Vec::new();
            self.servers[node as usize].command(task, command, &mut acts);
            self.deliver(node, acts);
        }
    }

    /// A PMI-1 line.
    fn one(&mut self, node: u32, task: u32, line: &str) -> String {
        self.send(node, task, format!("{line}\n").as_bytes());
        self.hear(node, task)
    }

    /// A PMI-2 message.
    fn two(&mut self, node: u32, task: u32, body: &str) -> String {
        self.send(node, task, format!("{:6}{body}", body.len()).as_bytes());
        self.hear(node, task)
    }

    fn hear(&mut self, node: u32, task: u32) -> String {
        let told = self.said.remove(&(node, task)).unwrap_or_default();
        String::from_utf8(told).unwrap()
    }
}

/// The body of a PMI-2 reply without its length, which is checked.
fn body(reply: &str) -> &str {
    let (length, body) = reply.split_at(6);
    assert_eq!(
        length.trim().parse::<usize>().unwrap(),
        body.len(),
        "{reply:?}"
    );
    body
}

#[test]
fn pmi1_greets_and_describes_the_job() {
    let mut step = Step::new(&[3, 3, 2]);
    let init = "cmd=init pmi_version=1 pmi_subversion=1";
    assert_eq!(
        step.one(1, 0, init),
        "cmd=response_to_init rc=0 pmi_version=1 pmi_subversion=1\n"
    );
    assert_eq!(
        step.one(1, 0, "cmd=get_maxes"),
        "cmd=maxes rc=0 kvsname_max=256 keylen_max=64 vallen_max=1024\n"
    );
    assert_eq!(
        step.one(1, 0, "cmd=get_universe_size"),
        "cmd=universe_size rc=0 size=8\n"
    );
    assert_eq!(
        step.one(1, 0, "cmd=get_appnum"),
        "cmd=appnum rc=0 appnum=-1\n"
    );
    assert_eq!(
        step.one(1, 0, "cmd=get_my_kvsname"),
        "cmd=my_kvsname rc=0 kvsname=5.2\n"
    );
    assert_eq!(
        step.one(1, 0, "cmd=get kvsname=5.2 key=PMI_process_mapping"),
        "cmd=get_result rc=0 value=(vector,(0,2,3),(2,1,2))\n"
    );
    assert_eq!(
        step.one(1, 0, "cmd=get kvsname=5.2 key=PMI_hwloc_xmlfile"),
        "cmd=get_result rc=1\n"
    );
}

#[test]
fn a_barrier_waits_for_every_task_of_every_node_and_shares_what_was_put() {
    let mut step = Step::new(&[2, 1]);
    for (node, task, key) in [(0, 0, "a"), (0, 1, "b"), (1, 0, "c")] {
        let put = format!("cmd=put kvsname=5.2 key={key} value=of-{key}");
        assert_eq!(step.one(node, task, &put), "cmd=put_result rc=0\n");
    }
    assert_eq!(
        step.one(0, 0, "cmd=get kvsname=5.2 key=c"),
        "cmd=get_result rc=1\n"
    );
    assert_eq!(step.one(0, 0, "cmd=barrier_in"), "");
    assert_eq!(step.one(1, 0, "cmd=barrier_in"), "");
    let released = step.one(0, 1, "cmd=barrier_in");
    assert_eq!(released, "cmd=barrier_out rc=0\n");
    assert_eq!(step.hear(0, 0), "cmd=barrier_out rc=0\n");
    assert_eq!(step.hear(1, 0), "cmd=barrier_out rc=0\n");
    for (node, key) in [(0, "c"), (1, "a"), (1, "b")] {
        let got = step.one(node, 0, &format!("cmd=get kvsname=5.2 key={key}"));
        assert_eq!(got, format!("cmd=get_result rc=0 value=of-{key}\n"));
    }
    // The next barrier takes only what was put since, and works like the first.
    assert_eq!(step.one(0, 0, "cmd=barrier_in"), "");
    assert_eq!(step.one(0, 1, "cmd=barrier_in"), "");
    assert_eq!(step.one(1, 0, "cmd=barrier_in"), "cmd=barrier_out rc=0\n");
}

#[test]
fn one_node_needs_no_client_for_a_barrier() {
    let mut server = Server::new(&setup(&[2], 0));
    let mut acts = Vec::new();
    for task in 0..2 {
        let (_, command) = wire::next(b"cmd=barrier_in\n").unwrap().unwrap();
        server.command(task, command, &mut acts);
    }
    assert!(acts.iter().all(|a| matches!(a, Act::Say(..))), "{acts:?}");
    assert_eq!(acts.len(), 2);
}

#[test]
fn pmi2_greets_puts_fences_and_gets() {
    let mut step = Step::new(&[1, 1]);
    let init = step.one(1, 0, "cmd=init pmi_version=2 pmi_subversion=0");
    assert_eq!(
        init,
        "cmd=response_to_init rc=0 pmi_version=2 pmi_subversion=0\n"
    );
    let full = step.two(
        1,
        0,
        "cmd=fullinit;pmijobid=5.2;pmirank=9;threaded=FALSE;thrid=0x1;",
    );
    assert_eq!(
        body(&full),
        "cmd=fullinit-response;thrid=0x1;rc=0;pmi-version=2;pmi-subversion=0;rank=1;size=2;\
         appnum=-1;debugged=FALSE;pmiverbose=FALSE;"
    );
    let id = step.two(1, 0, "cmd=job-getid;");
    assert_eq!(body(&id), "cmd=job-getid-response;rc=0;jobid=5.2;");
    let map = step.two(1, 0, "cmd=info-getjobattr;key=PMI_process_mapping;");
    assert_eq!(
        body(&map),
        "cmd=info-getjobattr-response;rc=0;found=TRUE;value=(vector,(0,2,1));"
    );
    let none = step.two(1, 0, "cmd=info-getjobattr;key=nothing;");
    assert_eq!(
        body(&none),
        "cmd=info-getjobattr-response;rc=0;found=FALSE;"
    );
    let put = step.two(0, 0, "cmd=kvs-put;key=k;value=x;;y;");
    assert_eq!(body(&put), "cmd=kvs-put-response;rc=0;");
    assert_eq!(step.two(0, 0, "cmd=kvs-fence;"), "");
    let fence = step.two(1, 0, "cmd=kvs-fence;thrid=t;");
    assert_eq!(body(&fence), "cmd=kvs-fence-response;thrid=t;rc=0;");
    assert_eq!(body(&step.hear(0, 0)), "cmd=kvs-fence-response;rc=0;");
    let got = step.two(1, 0, "cmd=kvs-get;jobid=5.2;srcid=0;key=k;");
    assert_eq!(
        body(&got),
        "cmd=kvs-get-response;rc=0;found=TRUE;value=x;;y;"
    );
    let bye = step.two(1, 0, "cmd=finalize;");
    assert_eq!(body(&bye), "cmd=finalize-response;rc=0;");
}

#[test]
fn a_node_attribute_may_be_waited_for() {
    let mut step = Step::new(&[2]);
    let asked = step.two(0, 1, "cmd=info-getnodeattr;key=shm;wait=TRUE;thrid=7;");
    assert_eq!(asked, "");
    let missed = step.two(0, 0, "cmd=info-getnodeattr;key=shm;wait=FALSE;");
    assert_eq!(
        body(&missed),
        "cmd=info-getnodeattr-response;rc=0;found=FALSE;"
    );
    let put = step.two(0, 0, "cmd=info-putnodeattr;key=shm;value=/dev/shm/x;");
    assert_eq!(body(&put), "cmd=info-putnodeattr-response;rc=0;");
    let woken = step.hear(0, 1);
    assert_eq!(
        body(&woken),
        "cmd=info-getnodeattr-response;thrid=7;rc=0;found=TRUE;value=/dev/shm/x;"
    );
}

#[test]
fn names_go_through_the_client() {
    let mut step = Step::new(&[1, 1]);
    assert_eq!(
        step.one(0, 0, "cmd=publish_name service=ocean port=tag#1"),
        "cmd=publish_result rc=0 info=ok\n"
    );
    assert_eq!(
        step.one(1, 0, "cmd=lookup_name service=ocean"),
        "cmd=lookup_result rc=0 info=ok port=tag#1\n"
    );
    let found = step.two(1, 0, "cmd=name-lookup;name=ocean;");
    assert_eq!(
        body(&found),
        "cmd=name-lookup-response;rc=0;info=ok;port=tag#1;value=tag#1;"
    );
    assert_eq!(
        step.one(1, 0, "cmd=unpublish_name service=ocean"),
        "cmd=unpublish_result rc=0 info=ok\n"
    );
    let gone = step.one(0, 0, "cmd=lookup_name service=ocean");
    assert_eq!(
        gone,
        "cmd=lookup_result rc=1 msg=no_such_service_or_taken\n"
    );
    let empty = step.one(0, 0, "cmd=lookup_name service=");
    assert_eq!(empty, "cmd=lookup_result rc=1 msg=bad_service_name\n");
}

#[test]
fn an_abort_goes_to_the_client_with_the_rank() {
    let mut step = Step::new(&[1, 2]);
    step.send(1, 1, b"cmd=abort exitcode=7 message=it broke\n");
    step.two(0, 0, "cmd=abort;isworld=TRUE;msg=and here too;xyz=1;");
    let want = [
        Up::Abort {
            rank: 2,
            code: None,
            why: "it broke".into(),
        },
        Up::Abort {
            rank: 0,
            code: None,
            why: "and here too".into(),
        },
    ];
    assert_eq!(step.aborted, want);
}

#[test]
fn what_is_not_offered_is_refused_rather_than_left_to_wait() {
    let mut step = Step::new(&[1]);
    let block = "mcmd=spawn\nnprocs=1\nexecname=a\ntotspawns=2\nspawnssofar=1\nargcnt=0\nendcmd\n";
    step.send(0, 0, block.as_bytes());
    assert_eq!(step.hear(0, 0), "", "the answer comes after the last");
    let block = block.replace("spawnssofar=1", "spawnssofar=2");
    step.send(0, 0, block.as_bytes());
    assert_eq!(
        step.hear(0, 0),
        "cmd=spawn_result rc=-1 msg=not_supported\n"
    );
    assert_eq!(
        step.one(0, 0, "cmd=getbyidx idx=0"),
        "cmd=unsupported rc=1 msg=not_supported\n"
    );
    let spawn = step.two(0, 0, "cmd=spawn;ncmds=1;thrid=3;");
    assert_eq!(
        body(&spawn),
        "cmd=spawn-response;thrid=3;rc=1;errmsg=not_supported;"
    );
    let connect = step.two(0, 0, "cmd=job-connect;jobid=x;");
    assert_eq!(
        body(&connect),
        "cmd=job-connect-response;rc=1;errmsg=not_supported;"
    );
    let disconnect = step.two(0, 0, "cmd=job-disconnect;jobid=x;");
    assert_eq!(
        body(&disconnect),
        "cmd=job-disconnect-response;rc=1;errmsg=not_supported;"
    );
    let session = step.two(0, 0, "cmd=session-get;thrid=7;");
    assert_eq!(
        body(&session),
        "cmd=session-get-response;thrid=7;rc=1;errmsg=not_supported;"
    );
    let version = step.one(0, 0, "cmd=init pmi_version=3 pmi_subversion=0");
    assert_eq!(
        version,
        "cmd=response_to_init rc=-1 pmi_version=1 pmi_subversion=1\n"
    );
}

#[test]
fn what_is_too_large_is_refused() {
    let mut step = Step::new(&[1]);
    let long = "v".repeat(VALUE + 1);
    let put = format!("cmd=put kvsname=5.2 key=k value={long}");
    assert_eq!(step.one(0, 0, &put), "cmd=put_result rc=1 msg=too_long\n");
    let key = format!("cmd=put kvsname=5.2 key={} value=1", "k".repeat(KEY + 1));
    assert_eq!(step.one(0, 0, &key), "cmd=put_result rc=1 msg=too_long\n");
    // The space holds only so much, but what is put again takes the room of what it replaces.
    let server = &mut step.servers[0];
    let big = vec![b'x'; VALUE];
    let mut stored = 0;
    while server.store(stored.to_string().into_bytes(), big.clone()) {
        stored += 1;
    }
    assert!(stored > 1000 && server.bytes <= SPACE);
    assert!(
        server.store(b"0".to_vec(), big.clone()),
        "in place of itself"
    );
    assert!(!server.store(b"more".to_vec(), big));
}

/// Any command of either protocol, mostly ones that are understood.
fn any_command() -> impl Strategy<Value = Vec<u8>> {
    let names = prop::sample::select(vec![
        "init",
        "get_maxes",
        "get",
        "put",
        "barrier_in",
        "publish_name",
        "lookup_name",
        "unpublish_name",
        "spawn",
        "abort",
        "finalize",
        "fullinit",
        "kvs-put",
        "kvs-get",
        "kvs-fence",
        "info-putnodeattr",
        "info-getnodeattr",
        "info-getjobattr",
        "name-publish",
        "name-lookup",
        "whatever",
    ]);
    let keys = prop::sample::select(vec![
        "pmi_version",
        "key",
        "value",
        "service",
        "port",
        "name",
        "wait",
        "thrid",
        "jobid",
        "totspawns",
        "spawnssofar",
    ]);
    let values = prop::sample::select(vec!["", "1", "2", "k", "TRUE", "PMI_process_mapping"]);
    let args = proptest::collection::vec((keys, values), 0..4);
    (names, args, any::<bool>()).prop_map(|(name, args, two)| {
        let args = args.iter().filter(|(_, v)| !v.is_empty());
        let body = args.fold(String::new(), |body, (k, v)| body + k + "=" + v + ";");
        if two {
            let body = format!("cmd={name};{body}");
            format!("{:6}{body}", body.len()).into_bytes()
        } else {
            format!("cmd={name} {}\n", body.replace(';', " ")).into_bytes()
        }
    })
}

proptest! {
    /// Whatever the tasks of several nodes send, in whatever order, nothing breaks, and no
    /// task is answered about a fence before all have reached it.
    #[test]
    fn any_commands_are_survived(
        commands in proptest::collection::vec((0_u32..2, 0_u32..2, any_command()), 0..60),
    ) {
        let mut step = Step::new(&[2, 2]);
        let mut entered = std::collections::BTreeSet::new();
        for (node, task, command) in commands {
            let fence = command.windows(10).any(|w| w == b"barrier_in")
                || command.windows(9).any(|w| w == b"kvs-fence");
            if fence {
                entered.insert((node, task));
            }
            step.send(node, task, &command);
            let released = step.said.values().any(|told| {
                let told = String::from_utf8_lossy(told);
                told.contains("barrier_out") || told.contains("kvs-fence-response")
            });
            if released {
                prop_assert_eq!(entered.len(), 4);
                entered.clear();
                step.said.clear();
            }
        }
    }
}
