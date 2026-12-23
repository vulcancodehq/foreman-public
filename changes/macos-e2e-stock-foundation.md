# test(e2e): run stock release binaries offline on a disposable macOS host

## What changed

Added `scripts/macos-e2e/run.ts`, an opt-in suite that provisions a disposable GitHub-hosted macOS runner and tests the ten production binaries on it. `prepare` builds two synthetic releases, throwaway keys and a local repository. `run` then uses only those sealed artifacts. It covers three scenarios: provisioning with a real upgrade between the two releases, isolation between accounts, and the lane process lifecycle.

The suite controls network access separately for each kind of process:

- **The seven Foreman accounts:** a PF anchor blocks and counts their TCP and UDP packets to any address other than `127.0.0.1` and `::1`. Lanes also cannot reach loopback ports below 49152. For each account, a negative control must advance the exact rule that covers each probe.
- **Founder probes and CLI commands that need no `sudo`:** a Seatbelt profile refuses every address except loopback. The probes must report the kernel's `EPERM`.
- **`foremand` and the commands that need `sudo`:** neither fence applies to them. Their protection is configuration, not enforcement:
  - Before each start or restart that the suite makes, it removes `FOREMAN_GITHUB_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN`, `MIRROR_PUSH_TOKEN`, `GIT_ASKPASS`, and the upper-case and lower-case forms of `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` from the login session. It then checks that the running `foremand` has none of these. The check also covers the process that `foreman upgrade` starts and the one that `launchd` starts after a `SIGKILL`. It does not cover other variables.
  - The commands themselves run with an allowlisted environment.
  - `foremand` reads a synthetic Pair configuration instead of the runner's.
  - While GitHub sync is configured, no repository is registered. Before one is registered, `foremand` restarts without sync.
  - Only `foreman upgrade` runs with the test-only `gh` on its `PATH`. It serves the two releases and refuses every other command.

After the scenarios, the runner stops every lane and service, takes a last PF sample and lowers the fence. A missing rule, a reset counter, an unexpected packet or a failed teardown fails the run.

The packaging tests now accept only the exact `cargo build` command in both build workflows. `check-rust-invariants.ts` refuses a test crate or the `test-support` feature in the dependency graph of the shipped packages.

## Why

The live sandbox was the only place that tested real accounts, `launchd`, `sudo`, Seatbelt and `foreman upgrade` together. This foundation tests them without GitHub credentials.

## Decisions

- The runner refuses every host except an opted-in GitHub-hosted runner without any trace of Foreman. No workflow calls it yet, and no scenario has run on a hosted runner.
- The PF anchor is a child of `com.apple/*`, because the stock ruleset never evaluates a new top-level anchor. The host's own rules stay unchanged.
- The seven UIDs are reserved before any account exists, so adding `foreman-routed` needs no rule reload, which would reset the counters.
- PF cannot fence the founder without cutting off the runner agent, which uses the same account.
- macOS resolves names in `mDNSResponder` under its own UID. PF therefore counts only direct DNS queries and the connections that follow a lookup.
- `launchd` gives every GUI job an `SSH_AUTH_SOCK`, so the suite does not claim that `foremand` runs without one.
- Public output holds only text, numbers and source lines that the suite defines. Raw command output stays in a private file on the runner, which no workflow may upload.
- The checkout checks cannot tell an APFS clone from a recursive copy, so they claim only a read-only base tree on an APFS volume.
- Foreman has no `logs` command. The suite proves that `foremand` reads a lane's output through the `thread_id` that `foreman lanes` reports.
- Issue #1990 is still open, so the suite expects the read-only replay workspace to stay behind. That check fails once the issue is fixed.
