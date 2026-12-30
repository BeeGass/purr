# ADR 0002: Service API Transport — Native RPC + REST + JSON Lines vs gRPC

- **Status**: Proposed (awaiting owner ratification for `T5.2.1`)
- **Date**: 2026-12-29

## Context

Slurm 25.11 exposes `slurmrestd` (JSON over HTTP/Unix socket) and its binary C RPC (`libslurm`).
Enterprise schedulers and orchestrators increasingly ask whether `purr` will also ship a gRPC
(HTTP/2 + Protobuf) API alongside its existing typed postcard/Unix/Noise-tunnel RPC and
`slurmrestd` ([`docs/rest.md`](../../docs/rest.md)).

Currently `purr` keeps its dependency tree small, pure-Rust, MIT-licensed, and fast to compile
without pulling in `tonic`/`prost`/`h2`/TLS stacks unconditionally. At the same time,
[`crates/cli/src/rest/serve/listen.rs`](../../crates/cli/src/rest/serve/listen.rs) warns operators
that TCP `slurmrestd` is unencrypted and expects a TLS reverse proxy in front.

## Decision

1. **Do NOT make gRPC a core controller protocol or unconditional dependency.**
   - Standardize the public service surface on three existing typed contracts:
     1. **Native typed RPC** (`postcard` over local Unix socket or Noise `NNpsk0` TCP tunnel) for
        `purr` CLI commands, daemons, and lowest-latency Rust integrations.
     2. **REST (`slurmrestd` / `purr rest`)** with `--json` schemas matching Slurm 25.11 workflows,
        plus native optional TLS (`T5.2.2` / `T5.2.3`) behind a cargo feature flag so plain local
        Unix-socket deployments stay lean and zero-TLS-cert.
     3. **Streaming JSON Lines / SSE** for job event watches (`squeue`/event feeds) and
        structured `--json` CLI output (`purr-cli`).

2. **Optional future gRPC gateway only as a separate adapter crate/feature.**
   - If a site requires Protobuf/gRPC, it ships as a stateless edge translator speaking the native
     typed RPC / `slurmrestd` boundary (never embedded into `purr-core` or `purr-ctld`'s event loop),
     keeping controller memory, attack surface, compile time, and `cargo deny` audits minimal.

3. **Security Posture.**
   - Unix sockets keep kernel `SO_PEERCRED` auth (`rest_auth/local`), refusing to trust remote/TCP
     callers without JWT (`rest_auth/jwt`).
   - Native TLS in `slurmrestd` (`T5.2.2`) uses a pure-Rust TLS implementation behind an opt-in
     feature with strict TLS 1.3 / 1.2 minimum, explicit cert/key reload checks, and optional mTLS
     client identity mapping, while preserving existing plain-HTTP warnings when TLS is disabled on
     non-loopback TCP binds.
   - No unauthenticated TCP listener is ever silently promoted to operator rights.

4. **Client Migration Guidance.**
   - Existing `slurmrestd` clients continue working against `purr rest` with Slurm-compatible JSON
     documents and SSE streams.
   - Automation seeking low-latency event streams without polling should consume SSE / JSON Lines
     or `purr`'s typed RPC watch API rather than polling `squeue`.
   - Any future gRPC gateway shares the same authorization, rate-limit, and scope-confinement rules
     enforced by `purr-ctld`.

## Consequences

- `T5.2.2` (`crates/cli/src/rest/serve/listen.rs`) adds opt-in native TLS (and mTLS option) with
  fail-closed bind checks on invalid cert/key material.
- `T5.2.3` (`crates/purr/tests/rest.rs`, `crates/purr/tests/rest_tls.rs`) verifies REST endpoints,
  JWT/local auth, SSE event delivery, and TLS/mTLS handshake + negative cert rejection.
- `purr-core` and `purr-ctld` avoid `tonic`/`prost`/`h2` bloat, keeping `cargo deny` and single-node
  footprint small.
- `docs/rest.md` should note this decision once ratified.
