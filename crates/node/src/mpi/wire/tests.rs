//! What MPICH's clients send, as they send it, and what hostile ones might.

use proptest::prelude::*;

use super::*;

/// The commands in `input`, which must be all of it.
fn all(input: &[u8]) -> Vec<Command> {
    let mut rest = input;
    let mut out = Vec::new();
    while !rest.is_empty() {
        let (used, command) = next(rest).unwrap().unwrap();
        out.push(command);
        rest = &rest[used..];
    }
    out
}

fn command(two: bool, name: &str, args: &[(&str, &str)]) -> Command {
    let args = args
        .iter()
        .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()));
    Command {
        two,
        name: name.into(),
        args: args.collect(),
    }
}

fn sized(body: &str) -> Vec<u8> {
    format!("{:6}{body}", body.len()).into_bytes()
}

#[test]
fn a_pmi1_line() {
    let input = b"cmd=init pmi_version=1 pmi_subversion=1\ncmd=get_maxes\n";
    let want = [
        command(
            false,
            "init",
            &[("pmi_version", "1"), ("pmi_subversion", "1")],
        ),
        command(false, "get_maxes", &[]),
    ];
    assert_eq!(all(input), want);
}

#[test]
fn values_and_messages_keep_their_spaces() {
    let got = all(
        b"cmd=put kvsname=3.0 key=k-1 value=a b=c  d\ncmd=abort exitcode=7 message=it is over\n",
    );
    assert_eq!(got[0].get("value"), Some(&b"a b=c  d"[..]));
    assert_eq!(got[0].get("key"), Some(&b"k-1"[..]));
    assert_eq!(got[1].get("message"), Some(&b"it is over"[..]));
    assert_eq!(got[1].number("exitcode"), Some(7));
}

#[test]
fn a_pmi1_spawn_is_one_block_for_each_command() {
    let block =
        "mcmd=spawn\nnprocs=2\nexecname=a b\ntotspawns=1\nspawnssofar=1\nargcnt=0\nendcmd\n";
    let got = all(format!("{block}cmd=finalize\n").as_bytes());
    assert_eq!(got[0].name, b"spawn");
    assert_eq!(got[0].get("execname"), Some(&b"a b"[..]));
    assert_eq!(got[0].number("spawnssofar"), Some(1));
    assert_eq!(got[1].name, b"finalize");
}

#[test]
fn a_pmi2_message_has_its_length_in_front() {
    let input = [
        sized("cmd=kvs-put;key=k;value=a;;b;"),
        sized("cmd=kvs-fence;thrid=0x1;"),
    ]
    .concat();
    let want = [
        command(true, "kvs-put", &[("key", "k"), ("value", "a;b")]),
        command(true, "kvs-fence", &[("thrid", "0x1")]),
    ];
    assert_eq!(all(&input), want);
    // The first word of a PMI-2 client is a line.
    assert!(!all(b"cmd=init pmi_version=2 pmi_subversion=0\n")[0].two);
}

#[test]
fn an_incomplete_command_is_waited_for() {
    let whole = [
        &b"cmd=get kvsname=1.0 key=k\n"[..],
        &sized("cmd=finalize;"),
        b"mcmd=spawn\nnprocs=1\nendcmd\n",
    ];
    for input in whole {
        for end in 0..input.len() {
            assert_eq!(next(&input[..end]), Ok(None), "{:?}", &input[..end]);
        }
    }
}

#[test]
fn nonsense_is_refused() {
    let long = [&b"cmd=put value="[..], &vec![b'a'; LONGEST]].concat();
    let cases: [&[u8]; 9] = [
        b"hello\n",
        b"G\n",
        b"   -12cmd=x;",
        b"999999cmd=x;",
        b"    4zzzzzzzz",
        b"    4key=",
        b"cmd= \n",
        &long,
        b"mcmdx\n\n",
    ];
    for input in cases {
        assert_eq!(
            next(input),
            Err(Garbled),
            "{:?}",
            &input[..input.len().min(40)]
        );
    }
}

#[test]
fn a_reply_reads_back_as_it_was_written() {
    let args: &[(&str, &[u8])] = &[("rc", b"0"), ("value", b"a;b c")];
    let line = reply(false, "get_result", args, None);
    assert_eq!(line, b"cmd=get_result rc=0 value=a;b c\n");
    assert_eq!(all(&line)[0].get("value"), Some(&b"a;b c"[..]));
    let long = reply(true, "kvs-get-response", args, Some(b"0x7f"));
    assert_eq!(
        &long[..LENGTH],
        format!("{:6}", long.len() - LENGTH).as_bytes()
    );
    let got = &all(&long)[0];
    assert_eq!(got.get("value"), Some(&b"a;b c"[..]));
    assert_eq!(got.args[0], (b"thrid".to_vec(), b"0x7f".to_vec()));
    // A newline cannot end a PMI-1 reply early.
    let cut = reply(false, "x", &[("value", b"a\nb")], None);
    assert_eq!(cut.split(|&b| b == b'\n').count(), 2, "one line");
}

proptest! {
    /// Whatever a task sends, it is understood or refused, never more than it sent is taken,
    /// and where it comes in pieces makes no difference.
    #[test]
    fn any_bytes_are_taken_in_steps(
        input in proptest::collection::vec(
            prop_oneof![
                Just(b"cmd=".to_vec()),
                Just(b"mcmd=".to_vec()),
                Just(b"endcmd\n".to_vec()),
                Just(b"     9".to_vec()),
                Just(b"value=".to_vec()),
                Just(b"; =\n".to_vec()),
                proptest::collection::vec(any::<u8>(), 0..8),
            ],
            0..24,
        ),
        cut in any::<prop::sample::Index>(),
    ) {
        let input = input.concat();
        let whole = next(&input);
        if let Ok(Some((used, _))) = &whole {
            prop_assert!(*used <= input.len() && *used > 0);
            // A prefix that holds the command says the same; a shorter one says nothing yet.
            let end = cut.index(input.len() + 1);
            let part = next(&input[..end]);
            if end >= *used {
                prop_assert_eq!(&part, &whole);
            } else {
                prop_assert_eq!(part, Ok(None), "a command is not refused before it is all there");
            }
        }
    }
}
