# Security

Please do not report a vulnerability in a public issue. Use
[a private report](https://github.com/BeeGass/purr/security/advisories/new) instead. Say which
version and which configuration it concerns, what somebody could do, and how to see it.

You will get an answer as soon as somebody has looked at it. Fixes go into the latest version.

## What counts

purr runs jobs of users who do not trust each other, with a daemon that is root. Everything that
lets one of them

- run something as another user or as root,
- read or change what belongs to another user's jobs,
- get at resources that a limit was to keep from them,
- or keep the daemon from serving others,

is a vulnerability. So is anything that lets a host without the cluster's key take part in it.

What is known and meant to be so:

- Whoever has the key of a cluster can act as any user there, as with munge.
- Whoever has the key that two clusters share can act in each of them as any user whose id is 1000 or
  more, but not as root or another user of the system, and not as an operator.
- A daemon that does not run as root protects its own user from accidents, not from intent.
- Shards of a GPU are not a wall: jobs on the same card share its time and can crowd each other's
  memory. `EnforceShards=yes`, which is off by default, ends the one that takes too much. Guests are
  always held to theirs.
- With a `slurm.conf`, memory, cores and devices are only enforced if `cgroup.conf` says so, as in Slurm.
- Agent scopes keep programs from doing harm by accident. A job has all the rights of its user.
