# Testing

[AGENTS.md](../AGENTS.md#tests) defines the critical paths and testing rules. Use those paths when refining Done-when items and reviewing a change. A Done-when item describes observable behaviour; it does not require a separate test. The existing suite may already cover it.

## Choose the behaviour and boundary

A critical-path change adds or extends a test that fails without the change; a fix reproduces the reported failure. Outside those paths, test logic that is easy to get wrong. Cheap unit tests of tricky pure logic remain welcome anywhere. Docs, skills, prompts, templates, help text and configuration do not get new tests just to pin their contents.

Start with a pure function over a synthetic `Snapshot` or plain data. Give it inputs that distinguish the intended behaviour from a plausible mistake, and assert the returned state, finding or plan. Do not export a private helper solely to test it. If the behaviour belongs to a command, call its `run` function in process. Reserve a CLI process for exit status and stdout/stderr wiring, with one process per mechanism rather than per input variant.

For example, [the tracker operation tests](../crates/foremand/tests/integration/tracker_ops.rs) exercise `foremand`'s RPC handlers with [`foremand::test_support::MockTrackerClient`](../crates/foremand/src/test_support/mod.rs). Reuse that shape:

1. Build synthetic issue, config and response data for the behaviour.
2. Supply the command's existing dependency object with fake reads and writes; never call the live repository. Use a temporary state directory when the command stores local state, and register cleanup even if an assertion fails.
3. Await `run` with the actual CLI argument array. Capture console output only when output is part of the behaviour, restoring it in cleanup.
4. Assert the exit status and resulting state or write arguments. Assert call order or counts only when they define the behaviour, such as read-before-write, one write or no retry.

Commands have different injection seams. Read the adjacent tests and the command's dependency type rather than inventing a common test-only API. Tests never touch the network or write to another repository.

## Assert behaviour, not prose

A sentence check over a skill, prompt, reference, template or document fails when wording improves without detecting whether the system obeys the rule. A rule's enforcer is an observable CLI field, refusal or lint rule. Matching the rule's wording is not an enforcer.

Keep mechanical consistency checks: commands, flags, events, JSON fields and parsed markers named by prose must exist, and links must resolve. [The documentation checks](../test/docs.test.ts) already cover links and the documentation index. Extend [the prose consistency checks](../test/prose-consistency.test.ts) for named schema fields and parsed markers. Extend the relevant consistency check when necessary rather than adding a regex test for each paragraph. Human-readable wording may be asserted only when `docs/` documents it as behaviour.

## Inject time and coordination

Fixed sleeps and wall-clock polling make tests depend on machine load. Pass an injected `now` to the existing seam and derive all dates from it. Advance that clock to exercise expiry or ordering; never compare a fixed fixture date with the real date. Replace waits with an injected sleep or an explicit gate.

[`Clock` and `Sleeper`](../crates/foreman-github/src/clock.rs) supply clock and sleep overrides for GitHub transport calls in [crates/foreman-github](../crates/foreman-github/src/lib.rs) so rate-limit and retry tests exercise reset hints without real sleeps. In Node-based tooling tests, inject a fake `Command` or clock parameter rather than calling live tools or waiting on wall-clock timers.

For ordering, use `Promise.withResolvers` gates instead of hoping a task starts during a sleep:

```ts
const entered = Promise.withResolvers<void>();
const release = Promise.withResolvers<void>();
const pending = operation(async () => {
  entered.resolve();
  await release.promise;
});
await entered.promise;
try {
  assertIntermediateState();
} finally {
  release.resolve();
  await pending;
}
```

`operation` and `assertIntermediateState` stand for the existing operation and the assertion at its injected boundary. Release the gate in cleanup so an assertion failure cannot leave work pending.

A Rust test that must wait for work in another thread or process waits for its condition with `wait_for_condition` or `wait_until_async` from [`foreman-test-support`](../crates/foreman-test-support/src/proc.rs), bounded by `HANG_GUARD`. That bound only stops a hung test. Do not estimate how long the work takes, wrap a test body in a shorter deadline, or spin on `yield_now`: a loaded runner makes a test several times slower.

A test that drives a daemon step itself, such as `trigger_catchup_tick`, shares state with the daemon's background loops. Assert only what that step guarantees whichever of them runs first.

Tests run on macOS and Linux. Do not assume a particular pid is dead or free, that the test user is not root, or that a process has a particular name. When process identity is the behaviour, own the child or inject identity evidence through the existing seam.

## Extend the nearest table

Add a row to the nearest table-driven test before adding a new `test()`. One behaviour gets one test; variants belong in rows. Name a regression for the behaviour it protects and put it beside that behaviour's tests.

A table can contain input, expected output and a descriptive case name. Loop over its rows, call the public function and include the case name in assertion messages. A new variant should add data, not a second copy of setup and assertions. Keep separate behaviours separate when combining them would hide what failed.

## Use processes and serial execution deliberately

Use real child processes, signals, pipes or lock files only when their interaction is the behaviour under test. Put those test files in [test/support/serial-files.json](../test/support/serial-files.json). A planner branch or argument-validation case belongs in process even when the command can also launch a child.

A child that another test thread spawns holds a copy of every open descriptor until it execs, and on macOS it keeps a pipe or socket that was still being created. A Rust test must not assert that a listener refuses connections, or that a pipe reaches end of file, the moment it closes its own end while other tests in the executable spawn children. Exclude those spawns for the descriptor's whole lifetime, as the `foreman-ipc` unit tests do with `test_spawn_guard`.

`.cargo/config.toml` runs each Rust test executable with 4 threads. Set `RUST_TEST_THREADS` to override it for one run.

A crate with more than one Rust integration suite links them into one test executable: `tests/integration/main.rs` declares each suite as a module. Add a suite there rather than as another `tests/*.rs` file, which links a separate executable, and run it alone with `cargo test -p <crate> --test integration <suite>::`. The filter matches substrings, so no other suite name in the crate may end with `<suite>`. Suites share one process, so a Rust integration test must not change process-wide state such as environment variables, the current directory or the umask.

A new shared test should finish well under a second. If it cannot, explain why in the PR body. Prefer one process-boundary test for a mechanism plus fast data-driven coverage of its decisions. See [development](development.md#continuous-integration) for how the shared and serial groups run.

## Offline macOS suite

`scripts/macos-e2e/run.ts` tests Foreman's release binaries on a disposable `macos-15` runner, in three stock scenarios and three loopback scenarios against a fake GitHub on 127.0.0.1. `prepare` uses the network to build the fixtures and to install Playwright without a cache. During `run`, a PF fence blocks TCP and UDP from the Foreman service and lane accounts to every address except 127.0.0.1 and ::1. Loopback stays open for the local fixtures, but lane accounts cannot use ports below 49152. The fence does not cover the account that runs the job. `run` refuses any host that has not opted in. In the public repository, the `macos-e2e` job runs every scenario on one shard and uploads a synthetic summary. The job installs the Node dependencies before `prepare`, because the suite validates the JSON output of each command that `scripts/macos-e2e/lib/schema-guard.ts` maps against `contract/schema/command-results.schema.json`, and records the other commands in its private diagnostics.

The `macos-e2e-summary` job checks that summary with `node scripts/macos-e2e/verify-summary.ts --shards <n> --dir <dir>`. The directory must hold exactly one `macos-e2e-summary-shard-<i>/foreman-e2e-summary.json` for each shard. The verifier requires:

- every scenario to have run exactly once across the shards and passed, with at least one assertion and no failed or repeated one;
- passing delegated-acceptance assertions from the shard that ran `loopback-visual-qa-and-delegated`, and from no other;
- a PF fence that covered every Foreman account and blocked no unexpected packet;
- no skipped scenario, no run failure and no unknown field.

It exits `0` when the run passed, `1` on findings, and `2` on a usage error or a file that it cannot read or parse. Add a scenario to `scripts/macos-e2e/lib/plan.ts`, which both the runner and the verifier use.

## Formal verification

`pnpm verify:formal` runs every TLA+ baseline and its mutation proofs with Java and the pinned TLC JAR. `pnpm verify:formal:drift` compares working-tree bytes with the Git blob SHA-1 IDs in each manifest's `covered_files` map. It detects uncommitted edits and works in a shallow checkout. Drift diagnostics list each changed path with its audited and current blob IDs.

When changing covered Rust files, use `git diff <recorded-blob> <path>` to audit each change against the model. Update the TLA+ model, statechart, and mutation proofs as needed, then run `pnpm verify:formal`. Use `node scripts/verify-formal.ts --print-covered --model <name>` to refresh `covered_files` in the matching `.agents/skills/verify-*/SKILL.md`. Record the audited Rust commit as `sync_commit` for reference and rerun `pnpm verify:formal:drift`.

Land the Rust and manifest updates in the same PR. A squash merge preserves the audited contents and can pass immediately. If concurrent PRs leave a covered file on `main` with different bytes from the recorded blob, the drift check fails until the combined change is audited.

## Tier 3 impact triage

Run `node scripts/triage-impact.ts --validate` to validate the manifest against Cargo metadata. Add each new workspace crate to [the impact map](../verification/impact-map.yaml).

Evaluate a Git range with `--base <ref> --head <ref>`. Range mode reads the manifest from `--head` unless `--map <file>` names another one, such as the manifest of a trusted `main` checkout. It uses live Cargo metadata when the `--head` commit matches the checkout's `HEAD`. Supply `--metadata <file>` with Cargo metadata from the head checkout when evaluating another commit. Use `--files <csv>` or repeatable `--file <path>` to evaluate explicit paths. Pass `--repo <dir>` to select the checkout.

Evaluation with `--json` returns the per-path `files`, the ordered `floor_suites`, the `skip_e2e` flag, `unmapped_files`, and `ignored_release_metadata`. Success exits `0`. Usage and execution errors exit `2`.

## Tests that caught real regressions

These tests failed in CI between 2026-12-10 and 2026-12-26 because the product was wrong, or because a change to a CLI interface merged without its callers. Keep them when you remove tests.

| Test                                                                            | What it caught                                                      |
| ------------------------------------------------------------------------------- | ------------------------------------------------------------------- |
| `concurrent_store_open_serializes_initial_migrations_cleanly`                   | `SQLITE_BUSY` when several processes open the store (#1560)         |
| `graceful_shutdown_drains_in_flight_writes_and_rejects_post_shutdown_ops`       | Writes lost when they queue behind shutdown (#1639)                 |
| `founder_policy_and_safe_socket_bind`                                           | A socket lock that outlived its guard (#1665)                       |
| `dual_socket_channel_peer_isolation_and_lane_saturation_cannot_starve_founder`  | IPC permits released after the connection closed (#1713)            |
| `events_subscribe_replays_streams_live_recovers_lag_and_releases_permit_on_eof` | The same permit ordering, on event streams (#1713)                  |
| `opened_non_ui_pull_publishes_visual_classification`                            | A Visual QA gate revoked after a missing file listing (#1888)       |
| `output_is_logged_scrubbed_and_accounted_for`                                   | A lane log still open after its capture reported completion (#2033) |
| `land_cursor_anchoring_typed_events_and_lane_socket_against_real_foremand`      | A `pair land --park-armed` exit status that changed (#1803)         |
| `entry_routes_resolve_in_host_order_and_keep_raw_workflow_queries`              | A field moved out of the route listing (#1853)                      |

## Remove obsolete coverage with the change

Delete or rewrite tests of removed behaviour, superseded wording or repeated cases in the same PR, and list them in its body. Never delete or weaken a test of a critical path's current behaviour to make a change pass. Existing tests that this change does not make obsolete stay outside that cleanup.

`pnpm test:changed` also runs the skill inventories for `skills/` changes, the coordinator enforcer inventory for `test/` or `crates/` changes, the skill and CLI consistency inventories for `crates/foreman-cli/src/`, `crates/pair-cli/src/`, `crates/foreman-protocol/src/{events,admin}.rs`, `crates/foreman-contract/src/lint/`, and `crates/foremand/src/refine*`, the workspace, Pair skill, distribution and release inventories for `packages/pair/` changes, the workspace inventory for `packages/workflow/` changes, the contract inventories for `contract/` changes, the distribution and release inventories for `scripts/distribution/` and `scripts/release.ts`, the native packaging and release suites for `.github/workflows/release-binaries.yml`, the promotion and release suites for `.github/workflows/promote-release.yml` and the release state, publication and promotion modules in `scripts/packaging/`, the native packaging inventory for `scripts/packaging/`, `packaging/`, and `.github/workflows/ci.yml`, the third-party notices tests for `scripts/packaging/`, `packaging/`, `Cargo.lock`, `rust-toolchain.toml`, and `scripts/distribution/json.ts`, the formal verification tests for `crates/`, `verification/`, `.agents/skills/`, `scripts/verify-formal.ts`, and `.github/workflows/ci.yml`, and the documentation inventory for `docs/`, `README.md`, and `AGENTS.md`. Changes to `scripts/check-rust-invariants.ts` or `scripts/rust-source-ratchets.ts` select `test/rust-source-ratchets.test.ts`. Changes to `scripts/rust-test-selection.ts` or `scripts/test-rust-changed.ts` select `test/rust-test-selection.test.ts`. Changes to `verification/`, `crates/`, `scripts/triage-impact.ts`, `scripts/impact-map.ts`, `Cargo.toml`, `scripts/packaging/cargo-version.ts`, or `scripts/distribution/json.ts` select the Tier 3 impact map tests. It also selects every repo test (`test/*.test.ts`) that directly imports a changed support file under `test/support/`, including deleted or renamed-away paths. Importer sources come from the working tree and are read only when a support file changed. Selection resolves literal relative static imports, reexports, bare imports and dynamic imports with POSIX path normalisation; transitive imports, computed or template specifiers and filesystem reads do not count. All selection rules merge into one set, so each selected test runs once. Run the checks prescribed by [AGENTS.md](../AGENTS.md#changes-and-checks); this page adds no new check command. The repository's required checks remain required for documentation changes.
