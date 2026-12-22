---
name: verify-hosts
description: Verify installed Pair bytes and real Codex and Claude Code sessions in disposable homes against a loopback fixture.
---

# Verify installed hosts

Run from `test/hosts/verify-hosts/` in a checkout with Node 24 or newer,
Python 3 (stdlib only), Git, npm and the pinned hosts. Prepare the owning checkout
with `pnpm install` and `npm ci --ignore-scripts --prefix .ci` first.
Launch borrows dependencies only with byte-identical lockfiles, uses the owning
checkout's `.ci/bin` and `.ci/node_modules/.bin`, and never installs over the network.
A missing dependency blocks the check; the launch log names the remedy.

Use a unique, empty, absolute run directory outside Git, such as a newly created
`/tmp/verify-hosts-XXXXXX` directory. Every command below runs with that same
`VERIFY_RUN_DIR`. No real credentials are needed or inherited. All host configuration,
trust decisions, caches and sessions live under `<dir>/scratch/home`; helpers reject
the OS account's real home. Only a fake key and an ephemeral loopback server are used.

## Launch and readiness

`VERIFY_RUN_DIR=<dir> python3 -B helpers/launch.py`

Launch builds a release from the checkout's committed HEAD with `--commit`, ignoring
recipe overlays. For manual runs only, `VERIFY_RELEASE=<absolute-release-dir>` can
select an already assembled release. It verifies the release using its standalone
installer, records the dependency link and fixture process identity in `state/`,
and waits up to 20 seconds for `state/port`. The launch budget is 300 seconds.

`VERIFY_RUN_DIR=<dir> python3 -B helpers/doctor.py`

Doctor is read-only. It verifies the installed host versions against `.ci/package.json`,
the release inventory, the fixture process command and start time, and the private
health token on the loopback port. The runner's doctor timeout is 60 seconds.

## Named checks

- `test/hosts/verify-hosts#install`: `VERIFY_RUN_DIR=<dir> python3 -B helpers/drive.py install`
- `test/hosts/verify-hosts#enable`: `VERIFY_RUN_DIR=<dir> python3 -B helpers/drive.py enable`
- `test/hosts/verify-hosts#pair-command`: `VERIFY_RUN_DIR=<dir> python3 -B helpers/drive.py pair-command`

Run one named drive after launch and doctor. Drive installs Pair when
`state/installed.json` is absent. `install` compares every installed plugin byte
and enabled registration for both hosts. `enable` additionally starts fresh Codex
and Claude Code terminals, verifies installed skill discovery in a Codex loopback
turn, and checks Claude's `/pair:config` menu without a model request.
`pair-command` additionally exercises the installed Codex config skill through a
fixture-requested shell call and runs both installed Pair runners to verify global
and repository configuration paths. See [the feature map](features/README.md).
The runner allows 900 seconds for drive.

Evidence paths relative to `evidence/` are enumerated for each check in `checks.json`:
installation argv/results, session terminal captures, loopback requests and config
output. These use synthetic inputs only. This proves pinned
host plumbing, not real model authentication, model judgment, arbitrary host versions,
or hosted CI behavior. Claude coverage is menu discovery and installed runner invocation;
the fixture does not implement Claude model turns.

## Cleanup and outcomes

`VERIFY_RUN_DIR=<dir> python3 -B helpers/cleanup.py`

Always clean up, including after launch, doctor or drive fails. Cleanup checks the
run ownership marker and leaves an uninitialized directory alone. It removes its
recorded dependency symlink only if it still points to the recorded target, before
stopping processes with matching recorded start time and command. It removes
`scratch/` and `state/`, retains `evidence/`, and writes `evidence/cleanup.log`.
The runner allows 120 seconds and also sweeps tagged processes before deleting its
attempt worktree. Host environments preserve `FOREMAN_CHECK_RUN` and `TMPDIR`.

Foreman's runner owns outcome mapping and the pinned attempt record: launch/doctor
failure is blocked; drive exit 1 is failed; drive exit 0 with all listed evidence is
passed; absent evidence or abnormal drive completion is inconclusive. Helpers exit
2 if `VERIFY_RUN_DIR` is missing or relative. Never use these helpers to drive an
existing instance or the operator's real host configuration.
