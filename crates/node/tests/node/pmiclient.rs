//! A client of PMI-1 and PMI-2 as MPICH speaks them, run by the tasks of test steps:
//! `pmi VERSION [MODE [RANK [CODE]]]`. Its standard input is the socket of `PMI_FD`, so it is
//! started as `bash -c 'exec ME pmi 1 hello <&$PMI_FD'`.
//!
//! - `hello` (default): every rank puts a card, waits for the others and reads theirs.
//! - `abort`: after that, rank RANK aborts the step with CODE while the others wait for it.
//! - `exit`: rank RANK leaves with CODE without a word while the others wait for it.
//! - `names`: rank 0 publishes a name that the last rank looks up.

use std::collections::BTreeMap;
use std::process::exit;
use std::time::Duration;

struct Pmi {
    two: bool,
    buffer: Vec<u8>,
}

impl Pmi {
    fn send(&mut self, command: &str) {
        let bytes = if self.two && !command.starts_with("cmd=init ") {
            format!("{:6}{command}", command.len())
        } else {
            format!("{command}\n")
        };
        let mut rest = bytes.as_bytes();
        while !rest.is_empty() {
            let written = rustix::io::write(rustix::stdio::stdin(), rest).expect("write");
            rest = &rest[written..];
        }
    }

    fn fill(&mut self) {
        let mut chunk = [0; 4096];
        let read = rustix::io::read(rustix::stdio::stdin(), &mut chunk).expect("read");
        assert!(read > 0, "the server closed the socket");
        self.buffer.extend_from_slice(&chunk[..read]);
    }

    /// The next answer: its name and arguments.
    fn receive(&mut self, sized: bool) -> BTreeMap<String, String> {
        if sized {
            while self.buffer.len() < 6 {
                self.fill();
            }
            let length: usize = text(&self.buffer[..6]).trim().parse().expect("a length");
            while self.buffer.len() < 6 + length {
                self.fill();
            }
            let body: Vec<u8> = self.buffer.drain(..6 + length).skip(6).collect();
            let mut items = vec![Vec::new()];
            let mut bytes = body.into_iter().peekable();
            while let Some(byte) = bytes.next() {
                if byte == b';' && bytes.next_if_eq(&b';').is_none() {
                    items.push(Vec::new());
                } else {
                    items.last_mut().expect("an item").push(byte);
                }
            }
            return items.iter().filter_map(|i| pair(&text(i))).collect();
        }
        while !self.buffer.contains(&b'\n') {
            self.fill();
        }
        let end = self
            .buffer
            .iter()
            .position(|&b| b == b'\n')
            .expect("a line");
        let line = text(&self.buffer.drain(..=end).take(end).collect::<Vec<_>>());
        // A value is last and may have spaces.
        let (words, value) = line.split_once(" value=").unwrap_or((&line, ""));
        let mut all: BTreeMap<String, String> = words.split(' ').filter_map(pair).collect();
        if !value.is_empty() {
            all.insert("value".to_owned(), value.to_owned());
        }
        all
    }

    /// Sends a command and returns the answer, which must have the name `answer`.
    fn ask(&mut self, command: &str, answer: &str) -> BTreeMap<String, String> {
        self.send(command);
        let sized = self.two && !command.starts_with("cmd=init ");
        let got = self.receive(sized);
        assert_eq!(got.get("cmd").map(String::as_str), Some(answer), "{got:?}");
        assert_eq!(got.get("rc").map_or("0", String::as_str), "0", "{got:?}");
        got
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn pair(word: &str) -> Option<(String, String)> {
    let (key, value) = word.split_once('=')?;
    Some((key.to_owned(), value.to_owned()))
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

pub fn main(args: &[String]) -> ! {
    let arg = |i: usize| args.get(i).map(String::as_str);
    let two = arg(0) == Some("2");
    let mode = arg(1).unwrap_or("hello");
    let who: u32 = arg(2).and_then(|a| a.parse().ok()).unwrap_or(0);
    let code: i32 = arg(3).and_then(|a| a.parse().ok()).unwrap_or(3);
    let rank: u32 = var("PMI_RANK").parse().expect("a rank");
    let size: u32 = var("PMI_SIZE").parse().expect("a size");
    let id = var("PMI_JOBID");
    let mut pmi = Pmi {
        two,
        buffer: Vec::new(),
    };

    let version = if two {
        "2 pmi_subversion=0"
    } else {
        "1 pmi_subversion=1"
    };
    pmi.ask(
        &format!("cmd=init pmi_version={version}"),
        "response_to_init",
    );
    let (kvs, mapping) = if two {
        let hello = format!("cmd=fullinit;pmijobid={id};pmirank={rank};threaded=FALSE;");
        let got = pmi.ask(&hello, "fullinit-response");
        assert_eq!(got["rank"], rank.to_string());
        assert_eq!(got["size"], size.to_string());
        let kvs = pmi.ask("cmd=job-getid;", "job-getid-response")["jobid"].clone();
        let ask = "cmd=info-getjobattr;key=PMI_process_mapping;";
        let got = pmi.ask(ask, "info-getjobattr-response");
        (kvs, got["value"].clone())
    } else {
        let maxes = pmi.ask("cmd=get_maxes", "maxes");
        assert_eq!(maxes["keylen_max"], "64");
        assert_eq!(pmi.ask("cmd=get_appnum", "appnum")["appnum"], "-1");
        let universe = pmi.ask("cmd=get_universe_size", "universe_size");
        assert_eq!(universe["size"], size.to_string());
        let kvs = pmi.ask("cmd=get_my_kvsname", "my_kvsname")["kvsname"].clone();
        let ask = format!("cmd=get kvsname={kvs} key=PMI_process_mapping");
        let got = pmi.ask(&ask, "get_result");
        (kvs, got["value"].clone())
    };
    assert_eq!(kvs, id);

    let card = format!("card {rank}");
    if two {
        let put = format!("cmd=kvs-put;key=bc-{rank};value={card};");
        pmi.ask(&put, "kvs-put-response");
    } else {
        let put = format!("cmd=put kvsname={kvs} key=bc-{rank} value={card}");
        pmi.ask(&put, "put_result");
    }
    let fence = |pmi: &mut Pmi| {
        if pmi.two {
            pmi.ask("cmd=kvs-fence;", "kvs-fence-response");
        } else {
            pmi.ask("cmd=barrier_in", "barrier_out");
        }
    };
    fence(&mut pmi);
    let cards: Vec<String> = (0..size)
        .map(|other| {
            let got = if two {
                let ask = format!("cmd=kvs-get;jobid={id};srcid=-1;key=bc-{other};");
                pmi.ask(&ask, "kvs-get-response")
            } else {
                let ask = format!("cmd=get kvsname={kvs} key=bc-{other}");
                pmi.ask(&ask, "get_result")
            };
            got["value"].clone()
        })
        .collect();
    println!(
        "rank {rank} of {size} mapping {mapping}: {}",
        cards.join(", ")
    );

    match mode {
        "abort" if rank == who => {
            let abort = if two {
                "cmd=abort;isworld=TRUE;msg=enough;".to_owned()
            } else {
                format!("cmd=abort exitcode={code} message=enough")
            };
            pmi.send(&abort);
            std::thread::sleep(Duration::from_secs(60));
            exit(code);
        }
        "exit" if rank == who => exit(code),
        "abort" | "exit" => fence(&mut pmi),
        "names" => names(&mut pmi, rank, size, &fence),
        _ => {}
    }
    if two {
        pmi.ask("cmd=finalize;", "finalize-response");
    } else {
        pmi.ask("cmd=finalize", "finalize_ack");
    }
    exit(0);
}

fn names(pmi: &mut Pmi, rank: u32, size: u32, fence: &dyn Fn(&mut Pmi)) {
    let two = pmi.two;
    if rank == 0 {
        if two {
            let publish = "cmd=name-publish;name=meet;port=port of 0;infokeycount=0;";
            pmi.ask(publish, "name-publish-response");
        } else {
            let publish = "cmd=publish_name service=meet port=port-of-0";
            assert_eq!(pmi.ask(publish, "publish_result")["info"], "ok");
        }
    }
    fence(pmi);
    if rank == size - 1 {
        let port = if two {
            let ask = "cmd=name-lookup;name=meet;infokeycount=0;";
            pmi.ask(ask, "name-lookup-response")["value"].clone()
        } else {
            let ask = "cmd=lookup_name service=meet";
            pmi.ask(ask, "lookup_result")["port"].clone()
        };
        println!("found {port}");
    }
    fence(pmi);
}
