# Tests beyond `cargo test`

`cargo test --workspace` runs everything that needs neither root nor a GPU: the tests of each
crate, whole clusters of real daemons (`crates/purr/tests`), and short runs of the simulator. What
needs more is here.

## Virtual machines

```bash
docker build -t purr-vmtest tests/vm      # once
just vm                                   # or tests/vm/run-tests.sh
```

runs the tests that need root in throwaway virtual machines, so that they cannot hurt the machine
they run on:

| Test | What it does |
|---|---|
| `node` | The node daemon's own tests: limits, users, devices, bindings, on a real kernel |
| `system.sh` | The whole program with several users on one machine: who may do what, limits, the ways a job ends |
| `service.sh` | One machine installed as the [guide](../docs/installation.md) says, with the packaged unit under systemd |
| `hosts.sh` | Five machines, each a systemd container with a name, an address and a firewall of its own: a controller, two nodes, a login host and a second cluster. They restart, lose their network and their power |

[vm/README.md](vm/README.md) describes the machine and how to run a script of your own in it.

## GPUs

```bash
tests/gpu/spare.sh target/release/purr    # a minute and a half on an NVIDIA card
```

starts a cluster of its own on a real card, and checks that guests compute only while owners do
not, that memory is lent and given back, and that a job does not sit on an idle GPU. It needs
`nvcc` and a card with nothing else to do.
