//! What `squeue`, `sinfo` and `sacct` say about their options.

pub(crate) const SQUEUE: &str = "\
Usage: squeue [options]
Which jobs
  -A, --account=names     of these accounts
  -a, --all               in hidden partitions too; --hide is the default
  -j, --jobs[=list]       with these ids, as in 12,15_3
      --me, --notme       your own, or all others
  -n, --name=names        with these names
  -w, --nodelist=list     on these nodes, as in n[1-3]
  -p, --partition=names   in these partitions
  -R, --reservation=names of these reservations
      --running-over=time, --running-under=time
                          that have been running for more or less than this
      --scope=path        of this scope and those in it
  -t, --states=names      in these states, as in pending,running or all
  -u, --user=names        of these users
What about them
  -r, --array             a line for each task of an array
      --expand-patterns   the names of their files, and not the patterns
  -o, --format=format     these fields, as in \"%.18i %.9P %.8j\"
  -O, --Format=fields     these fields, as in JobID:18,Partition
      --helpformat        the fields there are
  -l, --long              more than usual
      --noconvert         sizes in the unit that they have
      --only-job-state    nothing but their state
      --start             when they are expected to start
  -s, --steps[=list]      their steps
How
  -M, --clusters=names    ask these clusters, or all
  -i, --iterate=seconds   again and again
      --json              as JSON
  -h, --noheader          without a line of headings
  -S, --sort=fields       in this order, as in P,t,-p with the letters of -o
      --help, --usage     this text
  -V, --version           the version
Known but without use here: --array-unique, --cluster-constraint, --federation,
--licenses (-L), --local, --priority (-P), --qos (-q), --sibling, --verbose (-v),
--yaml.
";

pub(crate) const SINFO: &str = "\
Usage: sinfo [options]
Which nodes and partitions
  -a, --all               hidden partitions too; --hide is the default
  -d, --dead              nodes that do not respond
  -n, --nodes=list        these nodes, as in n[1-3]
  -p, --partition=names   these partitions
  -r, --responding        nodes that respond
  -t, --states=names      nodes in these states, as in idle,mixed or drain&idle
What about them
  -e, --exact             nodes together only if they are alike in everything
  -o, --format=format     these fields, as in \"%9P %.5a %.6D %N\"
  -O, --Format=fields     these fields, as in Partition,Nodes,NodeList
      --helpformat        the fields there are
  -R, --list-reasons      why nodes are out of service
  -l, --long              more than usual
      --noconvert         sizes in the unit that they have
  -N, --Node              a line for each node
  -T, --reservation       reservations instead
  -s, --summarize         a line for each partition
How
  -M, --clusters=names    ask these clusters, or all
  -i, --iterate=seconds   again and again
      --json              as JSON
  -h, --noheader          without a line of headings
  -S, --sort=fields       in this order, as in P,-t with the letters of -o
      --help, --usage     this text
  -V, --version           the version
Known but without use here: --federation, --future (-F), --local, --verbose (-v),
--yaml.
";

pub(crate) const SACCT: &str = "\
Usage: sacct [options]
Which jobs: your own of today, unless you ask for others
  -A, --accounts=names    of these accounts
  -a, --allusers          of all users
  -C, --constraints=text  that asked for this --constraint
  -D, --duplicates        every run of a job that was requeued
  -E, --endtime=time      from before this
  -g, --gid=names, --group=names
                          of these groups
  -j, --jobs=list         with these ids, as in 12,15_3,17.batch
      --name=names        with these names
  -I, --ncpus=n[-n]       with so many CPUs
  -i, --nnodes=n[-n]      with so many nodes
  -N, --nodelist=list     that ran on these nodes
  -r, --partition=names   in these partitions
  -R, --reason=name       that waited for this reason
      --scope=path        of this scope and those in it
  -S, --starttime=time    from after this, as in 2026-12-24 or now-7days
  -s, --state=names       that were in these states between those times
  -k, --timelimit-min=time, -K, --timelimit-max=time
                          with a time limit of at least or at most this
  -u, --uid=names, --user=names
                          of these users
What about them
  -X, --allocations       jobs without their steps
      --array             arrays as they are named in squeue
  -B, --batch-script      the script of the jobs named with -j
  -b, --brief             job, state and exit code
      --expand-patterns   the names of their files, and not the patterns
  -o, --format=fields     these fields, as in JobID,State,Elapsed,MaxRSS%12
  -e, --helpformat        the fields there are
  -l, --long              more than usual
      --noconvert, --units=K|M|G|T|P
                          sizes in the unit that they have, or in this one
How
  -L, --allclusters       ask all clusters
  -M, --clusters=names, --cluster=names
                          ask these clusters
      --json              as JSON
  -n, --noheader          without a line of headings
  -p, --parsable, -P, --parsable2
                          fields with | between them, and with one at the end or not
      --delimiter=text    this instead of the |
  -T, --truncate          count only what lies between -S and -E
  -h, --help, --usage     this text
  -V, --version           the version
Known but without use here: --associations (-x), --completion (-c), --env-vars,
--federation, --file (-f), --flags (-F), --local, --qos (-q), --use-local-uid,
--verbose (-v), --wckeys (-W), --whole-hetjob, --yaml.
";

#[cfg(test)]
mod tests {
    use crate::args::table;
    use crate::opts::Takes;

    /// Every option that a command takes is explained, with its letter, and no other.
    #[test]
    fn every_option_is_mentioned() {
        for (name, spec, help) in [
            ("squeue", crate::squeue::OPTIONS, super::SQUEUE),
            ("sinfo", crate::sinfo::OPTIONS, super::SINFO),
            ("sacct", crate::sacct::OPTIONS, super::SACCT),
        ] {
            let options = table(spec);
            let ends = |c: char| !(c.is_ascii_alphanumeric() || c == '-');
            let words: Vec<&str> = help.split(ends).collect();
            for option in &options {
                // Slurm has this one twice.
                if option.long == "helpFormat" {
                    continue;
                }
                let long = format!("--{}", option.long);
                assert!(words.contains(&long.as_str()), "{name} {long}");
                let line = help.lines().find(|l| {
                    let mut words = l.split(ends);
                    words.any(|w| w == long)
                });
                let line = line.unwrap();
                if let Some(letter) = option.short {
                    let letter = format!("-{letter}");
                    let beside = line.split(ends).any(|w| w == letter);
                    let below = help.contains(&format!("{long} ({letter})"));
                    // It may stand on the next line there.
                    let wrapped = help.contains(&format!("({letter})"));
                    assert!(beside || below || wrapped, "{name} {letter}");
                }
                let explained = line.starts_with("  ") && !line.contains("--help,");
                if explained && !matches!(option.takes, Takes::Nothing) && option.long != "json" {
                    let value = [format!("{long}="), format!("{long}[=")];
                    assert!(value.iter().any(|v| line.contains(v)), "{name} {long}");
                }
            }
            for word in words.iter().filter(|w| w.starts_with("--") && w.len() > 2) {
                let known = options.iter().any(|o| o.long == &word[2..]);
                // The one that jobs are asked about, not sacct.
                assert!(known || *word == "--constraint", "{name} {word}");
            }
            assert!(help.lines().all(|l| l.len() <= 84), "{name}");
        }
    }
}
