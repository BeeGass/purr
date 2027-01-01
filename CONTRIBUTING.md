# Contributing

Bug reports, ideas, documentation and code are all welcome. A good way to begin is to try purr on a
machine of yours and to say what was in the way.

- [Do not read Slurm's source code](#do-not-read-slurms-source-code), please read this one first
- [How a change gets in](#how-a-change-gets-in)
- [Checks](#checks)
- [Compatibility](#compatibility)
- [Finding your way around](#finding-your-way-around)
- [Releases](#releases), for maintainers

## Do not read Slurm's source code

purr is under the MIT licence. Slurm is under the GPL. So that nobody can say that one contains the
other, whoever writes code here has not read the corresponding code there.

You may use:

- the public documentation: manual pages, the web site, release notes;
- what an installed Slurm does: run its commands and compare;
- descriptions of behaviour written by someone else who read the source, as long as they
  describe what happens and quote no code.

You may not use Slurm's source files, patches, or plugins derived from them, and that includes
asking a tool to translate or summarise them for you. If you have worked on a part of Slurm,
please leave the same part of purr to others and help elsewhere. If you want to describe a
behaviour that only the source reveals, open an issue with the description and let somebody else
implement it.

Say in the pull request where knowledge about a behaviour comes from.

## How a change gets in

`dev` is the integration branch for all feature and fix pull requests. `main` is protected and only
receives filtered promotion pull requests from `dev` once all required checks are green.

1. For anything larger than a repair, open an issue first, so that nobody works for nothing.
2. Fork the repository, branch from `dev`, and keep it to one thing.
3. Run [the checks](#checks) that your change is concerned with.
4. Open a pull request targeting `dev`. Use the [PR template](.github/pull_request_template.md)
   to explain what changes for users, where to review it, how to reproduce the result and
   what to do if deployment fails. Remove sections that do not apply.
5. All checks have to be green, a maintainer has to agree, and open questions have to be answered.
   A push after a review needs another look.
6. The pull request becomes one commit on `dev`, with its title as the first line. The title follows
   [Conventional Commits](https://www.conventionalcommits.org): `fix(node): rest while a slow client
   takes the last output`. The types are `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`,
   `chore`, `ci`, `build` and `revert`, the scope is a crate or a directory, and `!` before the colon
   marks what breaks something for people who use purr.

### Branch checks

Keep PRs to `dev` and `main` up to date with their base before merging. Both branches
require pull requests, linear history, resolved discussions and squash merges.
Force pushes and branch deletion are blocked. The code-owner review rule
is separate from the required checks. An owner exception for a self-authored PR
still requires the checks to pass.

| Check | Applies to | What it establishes |
|---|---|---|
| `title` | Both branches | The PR title follows the commit convention above. |
| `release-integrity` | Both branches | Workflow syntax and action pins, API guardrails, release metadata, distribution checksums, installer syntax and local dispatch fixtures. |
| `green` | Both branches | Every job required for the verified scope succeeded. Missing jobs and unexpected skips fail the check. |
| `no-harness` | `main` | The public tree excludes development-only paths. |
| `dev-ancestry` | `main` | Both the PR head and the proposed merge tree match a filtered commit on `dev`. |

The promotion checks use the policy scripts from the base revision. A PR changing
those scripts must therefore satisfy the current public rules too. See
[local verification](docs/API_AND_VERIFICATION.md#verification-commands) for the
equivalent checks you can run before opening a PR.

Every PR to `dev` runs the full CI suite. A promotion to `main` can reuse those
results when its head and proposed merge match the public files from that
exact tested commit. The promotion still checks ancestry, excluded paths,
packages and dependencies, then builds and exercises the Linux client and
controller. Fresh simulations run on the push after merge. Missing evidence
triggers full CI. See [how push CI works](docs/API_AND_VERIFICATION.md#how-push-ci-works)
for the decision and recovery steps.

GitHub deletes eligible topic branches after merge. The protected `dev` and
`main` branches remain. Run `git fetch --prune origin` to refresh remote-tracking
refs. Check `git worktree list` and save local work before removing any local
branch or linked checkout.

### Promoting `dev` to `main` (harness-free rule)

`dev` carries development-only LLM harness files and directories. `main` must **never** contain any
of these eight paths (at the repository root or in any subdirectory):

- `AGENTS.md`
- `CLAUDE.md`
- `.agents/`
- `.agent/`
- `.codex/`
- `.grok/`
- `.muse/`
- `.claude/`

To promote a verified `dev` commit into `main`:

1. Record the exact verified `dev` SHA. Create the promotion in a separate worktree or
   temporary Git index. Leave the integration branch intact.
2. Copy the tree at that SHA, excluding each of the paths above at every depth.
   Use the current `main` commit as the parent to keep the PR diff focused on the
   public changes. Sign the promotion and add a `Promoted-Dev-Commit: <full SHA>` trailer.
3. Verify zero matches before pushing or opening the PR:

   ```bash
   bash scripts/check_no_harness.sh --self-test
   bash scripts/check_no_harness.sh --ref HEAD
   python3 -B scripts/check_main_promotion.py --head HEAD --dev origin/dev
   ```

4. Open the promotion PR against `main`, confirm all required checks pass (including the
   `no-harness-on-main` workflow), and wait for explicit repository-owner approval before merging.
5. Compare the merged public tree to the verified promotion. Check the new push workflows
   independently of the PR run.

## Checks

```bash
just ci         # formatting, lints, tests
just prove      # Lean proofs, if you touched crates/core/src/sched
just model      # TLA+ models, if you touched how controller and nodes talk; 15 minutes on 8 cores
just simulate   # random histories with failures, if you touched crates/core
just vm         # tests that need root, in a virtual machine; tests/README.md says how to prepare it
```

- A bug fix comes with a test that fails without it. If the simulator found it, that is a test of
  the controller itself, and not only a seed: the next change shuffles what a seed does.
- A new optimisation comes with a test that compares it with the simple version.
- Test data must not contain names, paths or job histories of a real site.

## Compatibility

Scripts parse what the commands print. If purr and Slurm differ, that is a bug, unless
[docs/compatibility.md](docs/compatibility.md) lists the difference together with the reason. Reasons
are: Slurm's behaviour loses jobs, hurts somebody else, or cannot be right for anyone. "Ours is
nicer" is not one.

Stored formats and messages between daemons only grow at the end. An upgrade must be able to read
what an older version wrote, and must not end running jobs.

## Finding your way around

| Where | What |
|---|---|
| `crates/core` | The state machine and the scheduler. No clock, no input and output, no threads, and nothing that depends on the order of a hash table |
| `crates/conf` | `slurm.conf` and the grammars of times, sizes and host lists |
| `crates/net`, `crates/store`, `crates/sys` | Connections between hosts, the log on disk, and the few raw system calls |
| `crates/ctld`, `crates/node` | The two daemons around the core: the controller, and what starts and watches jobs |
| `crates/cli` | The commands |
| `crates/purr` | The program, and tests with whole clusters |
| `crates/sim` | The simulator, and `purr replay` |
| `proof` | The proofs in Lean and, in `proof/tla`, the models in TLA+ |
| `tests`, `bench` | What needs a virtual machine or a GPU, and the measurements against Slurm |
| `packaging` | Units, packages, the container image and the Windows launcher |

[The architecture](docs/design/architecture.md) explains how these fit together, and ends with the
rules that keep the design sound.

## Releases

1. On a branch from `dev`, update the workspace and standalone Cargo manifests and locks,
   Lean package, Python SDK, Windows installer, citation and man page. Keep the last published
   package checksums until the new downloads exist.
2. Start the newest entry in `CHANGELOG.md` with `## X.Y.Z (YYYY-MM-DD) — Short release title`.
   Give a concrete first action, upgrade requirements, compatibility, recovery steps and
   the scope of the tests. Use third-level headings within the entry. The
   [release template](packaging/release-notes.md) supplies the versioned downloads,
   verification commands and comparison link. Preview it with
   `python3 -B scripts/release_notes.py` and run `python3 -B scripts/test_release_notes.py`.
3. Run the *Models* workflow on the candidate. Dispatch *Release* on the same branch
   to test the installers and inspect the complete release page without publishing.
   Merge through `dev` and the normal filtered promotion to `main`.
4. Sign a new `vX.Y.Z` tag on the verified `main` commit and push only that tag.
   The release workflow checks the tag, ancestry, file set and package tests before
   attestation and publication. Verify the downloaded files against `SHA256SUMS`.
5. In a follow-up PR, run `scripts/pin_release_manifests.py` with the published version,
   checksum file and the SHA-256 and SHA-512 of GitHub's exact tag source archive.
   Verify the pins, then promote that PR through the same process.
6. Check the committed Nix input lock with
   `nix flake check --no-update-lock-file --all-systems --no-build ./packaging/nix`.
   Test the remote PR commit in a fresh profile using
   `nix run "github:BeeGass/purr/$SHA?dir=packaging/nix" -- version` and
   `nix profile add "github:BeeGass/purr/$SHA?dir=packaging/nix#purr"`, with
   `SHA` set to the reviewed commit. Repeat on `main` after promotion. A local
   checkout can write a missing lockfile and conceal a remote install failure.

## Security

Please report vulnerabilities [privately](SECURITY.md), not in a public issue.
