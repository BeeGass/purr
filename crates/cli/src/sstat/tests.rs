use purr_core::step::TaskUsage;
use purr_core::time::Time;

use super::*;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn task(number: u32, rss_kb: u64, cpu_us: u64) -> (String, TaskUsage) {
    let usage = TaskUsage {
        task: number,
        pids: vec![100 + number, 200 + number],
        rss_kb,
        cpu_us,
        ..TaskUsage::default()
    };
    (format!("n{}", number / 2), usage)
}

fn step() -> Running {
    Running {
        id: StepId::Num(2),
        name: "train".into(),
        start: Time(0),
        stopped: false,
        ntasks: 3,
        cpus: 6,
        nodes: vec!["n0".into(), "n1".into()],
        tasks: vec![
            task(0, 1024, 2_000_000),
            task(1, 3072, 1_000_000),
            task(2, 512, 3_000_000),
        ],
        gpu: None,
    }
}

fn value(step: &Running, name: &str) -> String {
    let line = Line {
        job: "7",
        step,
        tres: "cpu=6",
        no_convert: false,
    };
    line.value(name)
}

#[test]
fn extremes_say_which_task_and_where() {
    let step = step();
    assert_eq!(value(&step, "JobID"), "7.2");
    assert_eq!(value(&step, "MaxRSS"), "3M");
    assert_eq!(value(&step, "MaxRSSTask"), "1");
    assert_eq!(value(&step, "MaxRSSNode"), "n0");
    assert_eq!(value(&step, "AveRSS"), "1.50M");
    assert_eq!(value(&step, "MinCPU"), "00:00:01");
    assert_eq!(value(&step, "MinCPUTask"), "1");
    assert_eq!(value(&step, "AveCPU"), "00:00:02");
    assert_eq!(value(&step, "NTasks"), "3");
    assert_eq!(
        value(&step, "TRESUsageInMaxTask"),
        "cpu=2,fs/disk=0,mem=1,pages=0,vmem=0"
    );
    assert!(
        value(&step, "TRESUsageInTot").starts_with("cpu=00:00:06,fs/disk=0.00M,mem=4.50M"),
        "{}",
        value(&step, "TRESUsageInTot")
    );
    // Nothing is said of a step that has no tasks left to look at.
    let none = Running {
        tasks: Vec::new(),
        ..step
    };
    assert_eq!(value(&none, "MaxRSS"), "");
    assert_eq!(value(&none, "TRESUsageInAve"), "");
}

#[test]
fn the_step_is_chosen_as_slurm_chooses_it() {
    let with = |id| Running { id, ..step() };
    let all = || {
        vec![
            with(StepId::Batch),
            with(StepId::Num(0)),
            with(StepId::Num(3)),
        ]
    };
    let ids = |steps: Vec<Running>| steps.iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(
        ids(chosen(all(), Want::Default, false, "7").unwrap()),
        [StepId::Num(0)]
    );
    assert_eq!(chosen(all(), Want::Default, true, "7").unwrap().len(), 3);
    assert_eq!(
        ids(chosen(all(), Want::Step(StepId::Batch), false, "7").unwrap()),
        [StepId::Batch]
    );
    assert_eq!(
        chosen(vec![with(StepId::Batch)], Want::Default, false, "7").unwrap_err(),
        "No steps running for job 7"
    );
    assert_eq!(
        chosen(all(), Want::Step(StepId::Num(9)), false, "7").unwrap_err(),
        "StepId=7.9 not found running."
    );
}

#[test]
fn options_and_operands_name_jobs() {
    let options = parse(words("-j 7,8.1 9.batch -o jobid,maxrss%-6 -p")).unwrap();
    let jobs: Vec<String> = options.jobs.iter().map(|(s, _)| s.to_string()).collect();
    assert_eq!(jobs, ["7", "8", "9"]);
    assert_eq!(options.jobs[1].1, Want::Step(StepId::Num(1)));
    assert_eq!(options.jobs[2].1, Want::Step(StepId::Batch));
    assert_eq!(options.fields[1].width, 6);
    assert!(!options.fields[1].right);
    assert_eq!(options.parsable, Some(true));
    let mistake = |line: &str| match parse(words(line)) {
        Err(Stop::Fail(text)) => text,
        other => panic!("{line}: {other:?}"),
    };
    assert_eq!(
        mistake(""),
        "sstat: error: You didn't give me any jobs to stat.\n"
    );
    assert_eq!(
        mistake("-j abc"),
        "sstat: fatal: Bad job/step specified: abc\n"
    );
    assert_eq!(
        mistake("-j 1 -o nosuch"),
        "sstat: error: Invalid field requested: \"nosuch\"\n"
    );
}

#[test]
fn the_table_is_aligned_like_sacct() {
    let options = parse(words("-j 7 -o jobid,maxrss,ntasks")).unwrap();
    assert_eq!(
        header(&options),
        "JobID            MaxRSS   NTasks \n------------ ---------- -------- \n"
    );
    let pids = parse(words("-j 7 -i")).unwrap();
    assert_eq!(
        header(&pids),
        "JobID                    Nodelist                 Pids \n\
         ------------ -------------------- -------------------- \n"
    );
}

#[test]
fn each_node_lists_its_processes() {
    let view = JobsView::default();
    let people = People::default();
    let job = crate::running::tests::test_job();
    let found = Found {
        job: "7".into(),
        alloc: &job,
        facts: Facts {
            view: &view,
            config: None,
            people: &people,
        },
        steps: vec![step()],
    };
    let options = parse(words("-j 7 -i -P")).unwrap();
    assert_eq!(
        found.lines(&options),
        "7.2|n0|100,200,101,201\n7.2|n1|102,202\n"
    );
}
