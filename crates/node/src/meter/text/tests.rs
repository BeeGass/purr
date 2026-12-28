//! Tests that a meter's text reads back however it arrives, that garbage does no harm and that
//! descriptions count line by line.

use std::path::PathBuf;

use proptest::collection::vec;
use proptest::prelude::*;

use super::*;

fn file() -> impl Strategy<Value = PathBuf> {
    "/dev/(nvidia[0-9]|dri/renderD12[89])".prop_map(PathBuf::from)
}

fn figure() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0), 1..=MOST_MB]
}

fn share() -> impl Strategy<Value = Option<u8>> {
    proptest::option::of(0_u8..=100)
}

fn card() -> impl Strategy<Value = MeterCard> {
    let fields = (
        file(),
        figure(),
        figure(),
        share(),
        any::<u8>(),
        0..=MOST_MHZ as u32,
        proptest::option::of(any::<u64>()),
        any::<[bool; 2]>(),
    );
    fields.prop_map(
        |(file, mem_mb, used_mb, busy, temp, clock, energy_mj, [slowed, blind])| MeterCard {
            file,
            mem_mb,
            used_mb,
            busy,
            temp,
            clock,
            energy_mj,
            slowed,
            blind,
        },
    )
}

fn process() -> impl Strategy<Value = MeterUse> {
    let fields = (
        file(),
        1_u32..,
        figure(),
        share(),
        share(),
        share(),
        share(),
        share(),
        share(),
    );
    fields.prop_map(
        |(file, pid, used_mb, busy, sm, memory, tensor, pcie, nvlink)| MeterUse {
            file,
            pid,
            used_mb,
            busy,
            sm,
            memory,
            tensor,
            pcie,
            nvlink,
        },
    )
}

fn sample() -> impl Strategy<Value = MeterSample> {
    let parts = (vec(card(), 0..4), vec(process(), 0..6));
    parts.prop_map(|(cards, uses)| MeterSample { cards, uses })
}

fn written(samples: &[MeterSample]) -> String {
    let mut text = String::new();
    for sample in samples {
        sample.write(&mut text);
    }
    text
}

/// What a parser makes of bytes that arrive in pieces of this size.
fn parsed(bytes: &[u8], piece: usize) -> Vec<MeterSample> {
    let mut parser = Parser::default();
    let mut found = Vec::new();
    for piece in bytes.chunks(piece) {
        parser.feed(piece, &mut |s| found.push(s));
    }
    found
}

proptest! {
    #[test]
    fn what_is_written_reads_back(samples in vec(sample(), 0..5), piece in 1_usize..80) {
        prop_assert_eq!(parsed(written(&samples).as_bytes(), piece), samples);
    }

    #[test]
    fn of_what_is_cut_off_only_whole_samples_count(
        samples in vec(sample(), 1..4),
        at in any::<prop::sample::Index>(),
    ) {
        let text = written(&samples);
        let cut = &text[..at.index(text.len() + 1)];
        let whole = cut.split_inclusive('\n').filter(|l| *l == "end\n").count();
        prop_assert_eq!(parsed(cut.as_bytes(), 7), &samples[..whole]);
    }

    #[test]
    fn what_a_later_version_adds_is_skipped(
        samples in vec(sample(), 1..4),
        // Words that no version knows, with values: nothing that is a word of this one.
        news in vec("x[a-z=.]{0,8}( [0-9][0-9a-z]{0,4}){0,2}", 1..5),
    ) {
        let mut text = String::new();
        for (i, line) in written(&samples).lines().enumerate() {
            let new = &news[i % news.len()];
            // A line of its own, and more words at the end of a known one.
            let _ = writeln!(text, "{new}\n{line} {new}");
        }
        prop_assert_eq!(parsed(text.as_bytes(), 31), samples);
    }

    #[test]
    fn garbage_does_no_harm(
        parts in vec(
            prop_oneof![
                Just("gpu ".to_owned()), Just("use ".to_owned()), Just("end".to_owned()),
                Just("\n".to_owned()), Just(" pid ".to_owned()), Just(" busy ".to_owned()),
                Just(" memory ".to_owned()), Just(" temp ".to_owned()), Just(" ".to_owned()),
                "[0-9]{1,25}", "-?[0-9]\\.[0-9]", "\\PC{1,8}",
            ],
            0..200,
        ),
        bytes in vec(any::<u8>(), 0..64),
        piece in 1_usize..40,
    ) {
        let mut input = parts.concat().into_bytes();
        input.extend(bytes);
        input.extend(b"\nend\n");
        let samples = parsed(&input, piece);
        prop_assert!(!samples.is_empty());
        for sample in samples {
            prop_assert!(sample.uses.iter().all(|u| u.pid > 0 && u.used_mb <= MOST_MB));
            prop_assert!(sample.uses.iter().all(|u| u.busy.is_none_or(|b| b <= 100)));
            prop_assert!(sample.cards.iter().all(|c| c.mem_mb <= MOST_MB));
            prop_assert!(sample.cards.iter().all(|c| c.busy.is_none_or(|b| b <= 100)));
        }
    }
}

#[test]
fn extra_activity_must_be_a_percentage() {
    let sample = parsed(
        b"use /dev/null pid 12 hbm 102 sm 99 tensor -1 pcie invalid nvlink 100\nend\n",
        1,
    );
    let seen = &sample[0].uses[0];
    assert_eq!(
        (seen.sm, seen.memory, seen.tensor, seen.pcie, seen.nvlink),
        (Some(99), None, None, None, Some(100))
    );
}

#[test]
fn the_lines_of_the_design_are_understood() {
    let text = "gpu /dev/nvidia0 memory 97887 used 2338 busy 37 temp 65 clock 2100\n\
                use /dev/nvidia0 pid 12345 used 1800 busy 30\n\
                end\n";
    let card = MeterCard {
        file: "/dev/nvidia0".into(),
        mem_mb: 97887,
        used_mb: 2338,
        busy: Some(37),
        temp: 65,
        clock: 2100,
        energy_mj: None,
        slowed: false,
        blind: false,
    };
    let used = MeterUse {
        file: "/dev/nvidia0".into(),
        pid: 12345,
        used_mb: 1800,
        busy: Some(30),
        ..MeterUse::default()
    };
    let sample = MeterSample {
        cards: vec![card.clone()],
        uses: vec![used],
    };
    assert_eq!(parsed(text.as_bytes(), 1), [sample]);
    // What a line lacks stays unknown, and a use without a process is none.
    let text = "gpu /dev/nvidia0 blind slowed\nuse /dev/nvidia0 used 5\nend\n";
    let card = MeterCard {
        file: card.file,
        blind: true,
        slowed: true,
        ..MeterCard::default()
    };
    let sample = MeterSample {
        cards: vec![card],
        uses: Vec::new(),
    };
    assert_eq!(parsed(text.as_bytes(), 100), [sample]);
}

#[test]
fn neither_an_endless_line_nor_endless_lines_fill_memory() {
    let mut parser = Parser::default();
    let mut found = Vec::new();
    for _ in 0..100 {
        parser.feed(&[b'a'; LINE], &mut |s| found.push(s));
    }
    assert!(parser.line.len() <= LINE);
    parser.feed(b"\n", &mut |s| found.push(s));
    for _ in 0..3 * LINES {
        parser.feed(b"use /dev/nvidia0 pid 1\n", &mut |s| found.push(s));
    }
    assert!(parser.sample.uses.len() <= LINES);
    // A sample with lines left out is not believed; the one after it is.
    parser.feed(b"end\nuse /dev/nvidia0 pid 2\nend\n", &mut |s| {
        found.push(s);
    });
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].uses[0].pid, 2);
}

#[test]
fn a_description_counts_line_by_line() {
    let text = "gpu /dev/nvidia0 memory 97887 pci 0000:01:00.0\n\
                model /dev/nvidia0 NVIDIA RTX PRO 6000 Blackwell\n\
                gpu /dev/nvidia1 pci 0000:02:00.0 extra words\n\
                nvlink /dev/nvidia0 /dev/nvidia1 4\n\
                something new\n\
                nvlink /dev/nvidia1 /dev/nvidia0 4\n\
                model /dev/nvidia1 cut of";
    let first = Described {
        file: "/dev/nvidia0".into(),
        model: "NVIDIA RTX PRO 6000 Blackwell".into(),
        mem_mb: 97887,
        pci: "0000:01:00.0".into(),
        nvlinks: vec![("/dev/nvidia1".into(), 4)],
        slice: None,
    };
    let second = Described {
        file: "/dev/nvidia1".into(),
        pci: "0000:02:00.0".into(),
        nvlinks: vec![("/dev/nvidia0".into(), 4)],
        ..Described::default()
    };
    assert_eq!(descriptions(text), [first, second]);
    // However much a program writes, only so many GPUs are believed.
    let endless: Vec<String> = (0..2 * GPUS)
        .map(|n| format!("model /dev/g{n} x\n"))
        .collect();
    assert_eq!(descriptions(&endless.concat()).len(), GPUS);
}
