//! Development tools: fault runs, and replays of job histories.

mod bench;
mod compare;
mod faults;
mod fuzz_cmd;

use std::process::ExitCode;

const USAGE: &str = "usage:
  purr-sim faults [--seed N] [--from N] [--seeds N] [--threads N] [--trace]
      Play histories with faults. --seed plays one, with --trace every step of it.

  purr-sim fuzz [--seed N] [--from N] [--seeds N] [--steps N] [--threads N]
      Feed the controller extreme requests of ordinary users.

  purr-sim replay FILE --nodes [NAME:]COUNTxCORESxTHREADS,mem=SIZE[,gpus=N][,shards=N] ...
      [--columns NAMES] [--outage-min SECS | --no-outages] [--hold-cancelled] [--linger SECS]
      [--depths N,N] [--no-instant] [--list N]
      Replay the output of `sacct -a -X -P -o
      JobIDRaw,Partition,Submit,Eligible,Start,End,ElapsedRaw,TimelimitRaw,ReqTRES,State`
      under purr's scheduler and a model of Slurm's. --columns names the columns of a
      file without a header line.

  purr-sim synth [all|capability|throughput|gpu-lab|campus] [--seed N] [--days N]
      [--load SHARE] [--depths N,N] [--no-instant] [--list N]
      The same comparison on synthetic workloads of other kinds of sites.

  purr-sim whatif HISTORY CONFIG [CONFIG] [--columns NAMES] [--list N] [--hold-cancelled]
  purr-sim whatif --events DIR [--continuous] CONFIG [CONFIG]
      What the controller would have done with a history under other configurations; the
      same as `purr replay`.

  purr-sim bench [--nodes N,N] [--pending N,N] [--cap SECS] [--spare-cores N]
                    [--one-away-in N] [--maintenance-in MINUTES]
      Time the scheduler on a full, or nearly full, machine with a long queue.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((cmd, rest)) if cmd == "faults" => faults::run(rest),
        Some((cmd, rest)) if cmd == "fuzz" => fuzz_cmd::run(rest),
        Some((cmd, rest)) if cmd == "replay" => compare::replay(rest),
        Some((cmd, rest)) if cmd == "synth" => compare::synth(rest),
        Some((cmd, rest)) if cmd == "bench" => bench::run(rest),
        Some((cmd, rest)) if cmd == "whatif" => purr_sim::whatif::command("purr-sim whatif", rest)
            .map(|out| {
                print!("{out}");
                true
            }),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}
