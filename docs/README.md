# Documentation

### Use it

| | |
|---|---|
| **[Getting started](getting-started.md)** | Two minutes to a first job, without root and next to an installed Slurm |
| **[Commands](commands.md)** | `purr run` and the other plain commands, and what there is beyond Slurm: why a job waits, what GPUs really do, what happens in the cluster |
| **[Coding agents](agents.md)** | Scopes, budgets and JSON for programs that submit jobs |

### Run it

| | |
|---|---|
| **[Installation](installation.md)** | One machine, many machines, several clusters; replacing Slurm, going back, upgrades |
| **[Configuration](configuration.md)** | Which settings of `slurm.conf` count, and what `purr.conf` adds |
| **[Keeping GPUs busy](gpus.md)** | Measuring them, lending what is idle, ending jobs that only hold them |
| **[Operations](operations.md)** | Day to day: nodes, reservations, backups, and what happens when something fails |
| **[Compatibility](compatibility.md)** | Every deliberate difference from Slurm, and everything that is missing |

### Look inside

| | |
|---|---|
| **[Performance](performance.md)** | Measurements against Slurm, and how to repeat them |
| **[Correctness](correctness.md)** | Proofs, models, simulation and tests: what each of them covers and what it does not |
| **[Architecture](design/architecture.md)** | How it works, and why |
| **[Spare capacity](design/spare-capacity.md)** | The rules for using what is reserved but idle |
| **[Agent mode](design/agent-mode.md)** | The rules for scopes, keys and answers for programs |
| **[Accounts](design/accounts.md)** | What is kept, how limits hold jobs, and how usage and fair share are computed |
| **[Contributing](../CONTRIBUTING.md)** | Please read it before you read any of Slurm's source code |
