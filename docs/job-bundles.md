# Rerunning a batch job with pinned files

`sbatch --bundle` retains the submitted script, arguments, environment and
effective request along with the controller's job record. Pick the code
and inputs that must survive edits or deletion by adding repeatable
`--bundle-code PATH` and `--bundle-input PATH` options. Both accept a regular
file or a directory. For example, from a directory with `train.sh`, `src` and
`data/params.json`, run

```sh
sbatch --bundle --bundle-code src --bundle-input data/params.json \
       --export=PATH,SEED=42 -p main -t 30 train.sh --steps 10
purr rerun --verify 4711
purr rerun --verify --check-live 4711
purr rerun --save trial.bundle 4711
sha256sum trial.bundle
```

Use the job number returned by `sbatch`. Keep the expected digest with the
experiment record in a separate trusted location. To check and later submit
the saved file with `expected` set to that lower-case digest, run

```sh
purr rerun --verify --expect "$expected" trial.bundle
purr rerun --expect "$expected" trial.bundle
```

`--verify` does not run the program. It returns one `purr/bundle/1` JSON
object with the artifact digest, script and program digests, resolved
resources, hardware reported by the job and a list of pinned paths, types,
sizes, execute flags and content digests. `--check-live` additionally repeats
the selected walks on the client, relative to the job's recorded directory.
A missing, added or edited input, changed executable flag or rejected path
fails that check. The original script is already embedded and is not walked
unless selected explicitly. A normal rerun uses the saved bytes even when
the live comparison would fail.

## What the process receives

The original run and each rerun materialize the captured tree inside a fresh
per-attempt directory on the batch host. Capture reads the actual working
files, including edits and untracked files inside a chosen directory.
Git revision metadata alone cannot recover those bytes. The stored paths
remain relative to the new directory, so `src/main.py` remains `src/main.py`.
There is no fallback to the live tree for a missing relative input.

The helper runs with the job's identity and limits. It checks the envelope,
creates files and directories without following links, and replaces itself
with the original script and arguments. The new working directory is
private to the job user. The batch host removes the copy with its spool.
Write lasting results to `"$PURR_BUNDLE_ORIGIN"`, the original working
directory, or to an explicit shared destination. Ordinary batch redirections
still resolve from the original working directory. This directory and
parents for output paths must remain usable. `PURR_BUNDLE_SHA256` identifies
the embedded program and its inputs.

The copy is local to the batch node. Jobs that launch tasks on other nodes
must arrange distribution. The executing program retains the normal access
of the job user to absolute paths and external services. This facility does
not take a system image, freeze the clock or confine the program.

## Image manifests

`--bundle-image PATH` pins one nonempty manifest file and sets
`PURR_BUNDLE_MANIFEST` to its SHA-256. An existing `PURR_IMAGE_MANIFEST`
must match that value at launch. A job using OCI staging can pass the
recorded value to `purr image run`. For example, if `$layout` contains a
trusted OCI layout available on the batch host and `$cache` a protected
node-local directory, the job can use

```sh
purr image run --cache "$cache" --oci "$layout" "$PURR_BUNDLE_MANIFEST" -- srun ./consume
```

The manifest pin covers its exact bytes. Staging checks the referenced
configuration and layers. Those files must remain available separately.
The pin neither selects a runtime nor authenticates a publisher.

## Capture and disclosure rules

- Choose the input paths and working directory explicitly on the command
  line. Script directives and environment options cannot redirect capture.
  Inputs must be relative, non-hidden UTF-8 paths with no empty component,
  traversal or backslash. Capturing a named tree includes empty directories.
  Keep the working tree quiet during capture. This is a bounded file walk
  with metadata rechecks, without a filesystem-wide atomic snapshot.
- One envelope holds at most 512 entries, 16 path components per entry and
  4 MiB including the script and metadata. Filenames are limited to 255
  bytes per component and 1024 bytes per relative path. Symbolic links,
  hard-linked files, special files and overlapping selections are refused.
  The reader permits only ordinary private files and directories. Files
  have mode `0600` or `0700` according to the original executable bit.
- With selected paths, the default export is `NIL`. Pass an explicit list
  of application variables. The scheduler still supplies its job variables.
  `--export=ALL`, login environments, `--export-file`, `--throwaway` and
  `--cache` are excluded. The client rejects common credential names,
  hidden files and recognizable private keys. Inspect what you select.
  Arbitrary data and command arguments can still contain secrets.
- Plain `--bundle` retains the normal export behavior. A saved bundle
  contains actual environment values, even those hidden by `--show`. New
  files are created with mode `0600` without replacing an existing file.
  Preserve these permissions and use trusted directories. Only the owner
  or root can fetch the stored environment from the controller.

## Configuration, history and integrity

Bundled requests make the admitted partition list, time limit, retry choice,
invalid dependency policy and scheduled memory default explicit. Specify
memory when candidate partitions disagree. A completed job records the
partition and time limit actually used. Reruns still undergo current
authorization, resource limits and site policy. A saved file records the
job at the time of export, so prefer final records for stable comparisons.

The controller records `purr.program.v1` for scoped, tied and bundled batch
jobs. It identifies the post-policy program bytes and argument vector.
`purr.inputs.v1` identifies the pinned tree and its script. For a known
scope the controller also records `purr.branch.v1`, the fingerprint of
the cluster, UID, path and scope opening time. This identifies the scope
generation without storing its bearer credential. A rerun makes a new
submission and obtains fresh controller labels.

Saved layout 5 checksums the layout header and serialized record before
decoding. Layout 4 retains its original record checksum. Layouts 1, 2 and
3 remain readable. Verifying one of those older files requires
an independent expected digest. `--expect` always checks all file bytes,
including the header. An embedded checksum detects corruption. A party able
to replace the entire file can also replace its checksum. Use only trusted
jobs or a trusted external digest before submitting a saved program.
