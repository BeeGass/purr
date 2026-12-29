//! What the installed `srun` does with the same files.

use super::*;

fn argv(text: &str, ntasks: u32, task: u32) -> Vec<String> {
    Programs::parse(text, Some(ntasks))
        .unwrap()
        .argv(task)
        .unwrap()
}

/// The arguments of task 0 of a file with one line.
fn words_of(line: &str) -> Vec<String> {
    argv(&format!("0 p {line}\n"), 1, 0)[1..].to_vec()
}

#[test]
fn words_are_cut_quoted_and_escaped() {
    let cases: [(&str, &[&str]); 14] = [
        ("a  b\tc 'x y' ''", &["a", "b", "c", "x y", ""]),
        (
            "z'q'w \"dq\" 'q u  o%t' %t",
            &["zqw", "\"dq\"", "q u  o%t", "0"],
        ),
        (
            "c\\ d it\\'s a\\\\b \\\"x\\\"",
            &["c d", "it's", "a\\b", "\"x\""],
        ),
        ("%o %% %x %2t", &["0", "", "", "t"]),
        ("%\\t a\\%t b%%t", &["t", "a%t", "bt"]),
        ("x%", &["x"]),
        ("x\\", &["x"]),
        ("\\", &[""]),
        ("''''", &[""]),
        ("a #b '#'", &["a", "#b", "#"]),
        ("$HOME ~ *.sh", &["$HOME", "~", "*.sh"]),
        ("trailing   ", &["trailing"]),
        ("end\\\n  more", &["end", "more"]),
        ("", &[]),
    ];
    for (line, wanted) in cases {
        assert_eq!(words_of(line), wanted, "{line:?}");
    }
}

#[test]
fn the_offset_counts_as_the_line_lists_the_tasks() {
    let file = "1-2 p %o %t\n3,5 p %o\n4 p %o\n0 p\n* q %t %o\n";
    for (task, wanted) in [
        (1, "0 1"),
        (2, "1 2"),
        (3, "0"),
        (5, "1"),
        (4, "0"),
        (7, "7 7"),
    ] {
        assert_eq!(argv(file, 8, task)[1..].join(" "), wanted, "{task}");
    }
    assert_eq!(argv(file, 8, 0), ["p"]);
    assert_eq!(argv("1,0 p %o\n", 2, 0), ["p", "1"]);
}

#[test]
fn the_file_may_say_how_many_tasks_there_are() {
    let parse = |text: &str| Programs::parse(text, None).unwrap().ntasks;
    assert_eq!(parse("0-2 a\n3 b\n"), 4);
    assert_eq!(parse("* a\n"), 1);
    assert_eq!(parse("1- a\n0 b\n"), 2);
    assert_eq!(parse("  # said nothing\n\n0 a\n# more\n"), 1);
}

#[test]
fn what_is_wrong_is_said_as_slurm_says_it() {
    let fault = |text: &str, ntasks| Programs::parse(text, ntasks).unwrap_err();
    let line = |n, what: &str| Fault::Line(n, Some(what.to_owned()));
    assert_eq!(
        fault("x echo a\n", None),
        line(1, "Invalid task range specification (x)")
    );
    assert_eq!(
        fault("'0' p\n", None),
        line(1, "Invalid task range specification ('0')")
    );
    assert_eq!(
        fault("3-1 a\n0 b\n", None),
        line(1, "Invalid task range, 3-1")
    );
    assert_eq!(
        fault("0 a\n0 b\n1 c\n", None),
        line(2, "Duplicate record for task 0")
    );
    assert_eq!(
        fault("2-5 a\n0-3 b\n", None),
        line(2, "Duplicate record for task 2")
    );
    assert_eq!(
        fault("0-9 a\n", Some(3)),
        line(1, "Invalid task id, 3 >= ntasks")
    );
    assert_eq!(
        fault("* a\n0 b\n", None),
        line(2, "Task range specification with asterisk must be last")
    );
    assert_eq!(fault("0 \n1 c\n", None), Fault::Line(1, None));
    assert_eq!(fault("0 a 'un\n", None), line(1, "Unterminated quote"));
    assert_eq!(fault("0 a\n", Some(2)), Fault::Missing(1));
    assert_eq!(fault("", Some(2)), Fault::Missing(0));
    assert_eq!(fault("0 a\n2 b\n", None), Fault::Missing(1));
    assert_eq!(fault("0-1 a\n3 b\n2 c\n5 d\n", None), Fault::Missing(4));
}

#[test]
fn an_empty_item_of_a_list_is_passed_over_with_a_word() {
    let read = Programs::parse("0,,1 p\n", Some(2)).unwrap();
    assert_eq!(
        read.warnings,
        ["Invalid task range specification (0,,1) ignored."]
    );
    assert_eq!(read.argv(1).unwrap(), ["p"]);
}

#[test]
fn whatever_is_in_a_file_is_refused_or_read() {
    // Every file of a few characters that mean something.
    let alphabet = [
        '0', '1', '-', ',', '*', ' ', '\n', '\\', '\'', '%', '#', 'o',
    ];
    let mut file = String::new();
    for n in 0..12_u32.pow(4) {
        file.clear();
        let mut n = n;
        for _ in 0..4 {
            file.push(alphabet[(n % 12) as usize]);
            n /= 12;
        }
        for ntasks in [None, Some(2)] {
            if let Ok(read) = Programs::parse(&file, ntasks) {
                for task in 0..read.ntasks.min(4) {
                    assert!(read.argv(task).is_some(), "{file:?} {task}");
                }
            }
        }
    }
}
