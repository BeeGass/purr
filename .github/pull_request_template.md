<!-- Use a Conventional Commit title. Target dev for changes and main only for a verified promotion.
     Replace the prompts, delete unused rows and optional sections, and link evidence at the reviewed revision.
     Summarize the result first. Keep large logs in CI artifacts. Omit host paths, private jobs and credentials.
     Sign with the identity you intend to publish. Keep private email addresses private. -->

## What changes

<!-- Who needs this? What could they do before, and what can they do after this PR?
     Include the reason for the change, linked issue, limits and anything deliberately left out. -->

## How to try it

<!-- Give the smallest safe example, expected output and one refusal or recovery case.
     State prerequisites. Prefer dry runs, private state and synthetic data. -->

## Review by area

| File or component | Behaviour and design choice | Evidence to inspect |
|---|---|---|
| | | |

<!-- For a bug fix, include the failure before the change, why it occurred, and the regression test.
     For a scheduler change, explain the decision rule and which invariant or comparison protects it. -->

## Compatibility and operational impact

<!-- Cover existing scripts and flags, configuration, defaults, state format, wire protocol,
     upgrades and mixed versions where relevant. Describe new privileges, services or data writes.
     For Slurm behaviour, name the public documentation or observed commands used. -->

## Verification

| Check and exact command or run | Revision and environment | Result and limits |
|---|---|---|
| | | |

<!-- Separate passes, failures, checks still running, skips and untested cases.
     Include a reproducer for a simulator seed or model counterexample.
     For performance claims, link raw data, both builds, hardware, sample counts, units,
     percentiles and regressions. Distinguish logical nodes, containers and physical machines. -->

## Rollout and recovery

<!-- What should operators back up, check after deploying, and do if the change fails?
     Identify irreversible actions, data that cannot be reconstructed and any manual steps. -->

<!-- Keep this section for release and promotion PRs only. -->
## Release or promotion evidence

| Item | Value or link |
|---|---|
| Source PR and exact integrated dev commit | |
| Target branch, base commit and promotion head | |
| Public tree comparison and excluded-path checks | |
| Format, protocol and package versions | |
| Full Models run and package rehearsal | |
| Release notes preview, checksums and downstream pins | |

<!-- State what will publish, what is already published, and which checks or approvals remain.
     Include the Promoted-Dev-Commit trailer on the promotion commit. -->

## Reviewer checklist

- [ ] The examples and documentation match the implementation.
- [ ] A regression test covers each bug fix, with the original failure recorded above.
- [ ] Applicable checks passed, including `just ci` and relevant proof, model, simulation or VM checks. Exceptions are identified above.
- [ ] I followed the [clean-room contribution rules](https://github.com/BeeGass/purr/blob/dev/CONTRIBUTING.md#do-not-read-slurms-source-code) and did not read the corresponding Slurm source.
- [ ] Compatibility, deployment risks and the recovery procedure have been reviewed.
