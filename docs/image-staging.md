# Staging pinned image layers

Run inside a batch allocation with the same Purr version available on
each node. A local copy of one selected OCI image manifest and the blobs
it names must be accessible from the batch node. For example, with
`layout/blobs/sha256/` and the expected manifest digest in `$id`,

```sh
purr image stage --cache /local/nvme/"$USER"/layers --fanout=4 --oci layout "$id"
purr image run --cache /local/nvme/"$USER"/layers --oci layout "$id" -- srun ./consume
```

Use an absolute directory owned by the job user with no access for group
or others. A missing cache directory is created privately. The path must
refer to node-local storage. For tests on one shared filesystem, use
`--cache "$PWD/cache-%N"` to give different nodes different directories.
Keep parent directories protected from modification by other users.

For individual content files, use one or more `--layer SHA256 FILE`
pairs. SHA-256 identifiers are 64 lowercase hexadecimal digits with an
optional `sha256:` prefix. Pick the digest from a trusted source. The
command does not fetch from registries, choose an architecture from a
multi-platform index or check publisher signatures. It supports a pinned
version-2 image manifest up to 8 MiB, its single config and at most 254
layers. The limits also bound the number of files staged in one call.

## What is checked

1. The launcher obtains the allocation from the controller. One small
   step task on each node verifies cached blobs and reports hits. The
   job ID and attempt must match.
2. The launcher seeds the first node if necessary. Each parent sends to
   at most `--fanout` children, from 1 to 16, using the ordinary node
   connection. The receiver uses the job's Unix credentials and cgroup,
   checks the exact length and SHA-256, and publishes a read-only cache
   entry by atomic rename. A bad transfer leaves any old entry intact.
3. A missing destination is checked again and repaired directly from the
   original source. `--avoid-relay=NODE` makes that forwarder decline work.
   This can route around a failed relay when its receiver is still alive.
   A node that cannot report or verify the final content prevents launch.
4. A separate all-node check verifies the complete set. The launcher
   checks the current allocation again. `run` then replaces itself with the
   requested command. It passes `PURR_IMAGE_CACHE`, `PURR_IMAGE_DIGESTS`
   and, for OCI, `PURR_IMAGE_MANIFEST`. File names in the cache are
   lowercase digests. Expanding `%N` in the directory, constructing a
   runtime root filesystem and starting a container belong to the consumer.

A summary reports layers, nodes, hits, seeds, peer copies, direct repairs
and verified new payload bytes. The byte counter measures verified
destinations, excluding protocol overhead and failed attempts. A successful
cache check is a point-in-time observation. The same Unix user can change
a file later. Cache eviction and storage quotas are site responsibilities.

The [four-node test](../crates/purr/tests/cluster/image.rs) uses a five-byte
layer. With the intermediate relay disabled, it needs one seed, two peer
copies and one repair. The warm run sends no data. After same-length
corruption, one peer copy repairs the damaged node. A bad source prevents
the command from creating its marker. The [Lean model](../proof/PurrProofs/Fanout.lean)
proves unique descending parent links and the final receipt check. The
[TLA+ model](../proof/tla/Fanout.tla) checks four nodes, one layer, a failed
relay, a damaged transfer and repair. Neither establishes cryptographic
strength, physical interconnect performance or container isolation.
