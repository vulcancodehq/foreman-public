# Working in Foreman

Start with the task's issue, the relevant code, and the adjacent tests. Issues track work; the checkout shows implemented behaviour. The [contract](contract/CONTRACT.md) is the specification. The [design record](docs/design/0001-foreman-contract-and-architecture.md) explains the rationale; read only the sections you need. Read [docs/commands.md](docs/commands.md) in full for the complete CLI reference; [docs/README.md](docs/README.md) indexes the documentation. The code does not override the contract: change the contract first.

## Boundaries set by the founder

- **Foreman is issue-driven.** It dispatches work that already exists on GitHub. It never breaks ideas down into a backlog (that is the breakdown tool) and never keeps a private backlog. It files a single issue, or one Epic with leaves from work groomed in the session, only when the founder asks.
- **Deterministic core, LLM at the edges.** Computing state, ordering, conflicts, resource allocation, launching, watching and re-arming is code. Refinement, rulings, diagnosis and escalation belong to the coordinator skill. Do not move a mechanical decision into a prompt.
- **GitHub is the truth; foreman derives state.** Never read state back from labels, the project board, or foreman's own projections. The local ledger records only what foreman itself is doing.
- **Reads by default.** `lint`, `state` and `plan` never write. A command that writes to GitHub or launches a process says so in its name or its flags, and has a dry run.
- **No writes to other repositories** from tests, lanes or CI. Private CI may sync `vulcancodehq/foreman-public` for validation and native builds and dispatch `verify-candidate`, `sync-viewer` and `poll-e2e-prs` to `vulcancodehq/foreman-sandbox`. Pilot changes to another tracker are human items and need the founder's go-ahead.
- **Private data stays out of git.** Never commit snapshots of real repositories, issue bodies copied from them, lane transcripts or tokens. `.snapshots/` is ignored. Fixtures are synthetic.

## Architecture invariants (Foreman v2)

- **Latency and memory.** Keep Tokio out of `foreman-cli`, `pair-cli`,
  `foreman-contract` and the `--no-default-features` build of `foreman-ipc`.
  Keep CLI startup under 5 ms and RSS under 8 MiB. A warm `bootstrap` must
  take under 100 ms, a batch `launch` under 250 ms and APFS copy-on-write
  workspace provisioning under 50 ms. Keep cleanup O(1) on the exit path
  with a single `rename`, then reap in the background.

- **Hot paths.** Never add per-call `sudo`, recursive filesystem walks or
  probes that spawn multiple processes to `launch` or `doctor`. Prefer
  persistent Unix sockets authenticated with `LOCAL_PEERCRED` for service
  calls and direct Rust system calls or `nix` for local work. Avoid embedded
  `sh -c` one-liners.

- **Shared code.** Write as little code as possible. Reuse `foreman-ipc`,
  `foreman-git`, `foreman-runtime`, `foreman-test-support` and established
  ecosystem crates. Never strip responsibilities from shared abstractions
  such as `WorkspaceReaper` to fit a second backend.
  Use only `rustls` and `ring` for TLS and crypto. Exclude `aws-lc-rs`,
  `rsa`, `reqwest 0.13` and `rustls-platform-verifier` from both direct
  and transitive dependencies.

- **macOS isolation.** Enforce kernel peer credentials (`LOCAL_PEERCRED`
  via `getpeereid()`) on `foreman-brokerd`, `foreman-relayd`,
  `foreman-reviewerd`, `foreman-qad`, `foreman-diagd` and `foremand-lane.sock`.
  For lane authority, also require a per-lane 256-bit HMAC capability
  bound to the repository, issue, attempt and account. Never trust `SUDO_USER`
  or caller-supplied identity. Never store raw GitHub App PEMs in
  founder or lane homes. `foreman doctor --strict` must pass when documented
  optional accounts such as `foreman-routed` are absent.

- **SQLite.** Migrations in `crates/foreman-store/migrations/` are append-only.
  Before adding a migration or a parallel boolean or sub-state column for
  an edge case, exhaust ways to simplify the state machine or transaction.
  Gather async I/O inputs first, then derive state with pure code and persist
  each multi-step transition once, inside one atomic `write_tx`. Never derive
  events, notices or telemetry from a snapshot read before the transaction and
  reconcile them afterwards.
  `Store::shutdown()` must never wait on unpolled futures. Never reserve
  the entire queue with `reserve_many(max_capacity())` during shutdown.

- **BSD portability.** Test every `sh -c` snippet with the real `/bin/sh` on
  macOS. Put `--` before the mode or owner in `chmod -- <mode> <path>` and
  `chown -- <owner> <path>`. Use `/usr/bin/env -C <dir>` to enter a restricted
  workspace after `sudo` switches users. Never set `cmd.current_dir` to that
  workspace before `sudo`.

## Implementation

- Add a behavioural rule to the coordinator or Pair implement skill only in the same change as its enforcer: a CLI field, refusal or lint rule. A test matching a rule's wording is not an enforcer. Remove a guard that merely restates a CLI refusal.

- Host adapter sources live in `packages/pair/hosts`; `scripts/distribution` generates artifacts outside the checkout. Never commit generated runtime copies. Distribution or host adapter changes run `pnpm test:hosts` locally before submitting.

- **Rust workspace (`crates/`).** The Foreman CLI (`crates/foreman-cli`), control plane (`crates/foremand`), isolated sidecars (`foreman-brokerd`, `foreman-relayd`, `foreman-reviewerd`, `foreman-qad`, `foreman-diagd`), contract/planner (`crates/foreman-contract`), and Pair CLI (`crates/pair-cli`) are compiled Rust crates pinned by `rust-toolchain.toml` and `Cargo.lock`.
- **Node tooling (`scripts/`, `test/`, `packages/workflow/`).** Node 26, pnpm, TypeScript run directly: erasable syntax only, `.ts` import specifiers, no build step. Use Node's built-ins before adding a dependency; `package.json` lists what is installed.
- `pnpm lint:code` fails when a file gains an Oxlint warning: fix new warnings instead of raising `scripts/lint-budget.json`, and run `pnpm lint:budget` when a change removes warnings. Prefer discriminated unions over optional fields, boolean flags and status strings.
- `pnpm check:rust-invariants` (`scripts/check-rust-invariants.ts` and `scripts/rust-source-ratchets.ts`) enforces zero-Tokio normal dependency trees, banned TLS/crypto crates across targets, feature gates and the `--force-warn` Clippy, suppression-attribute and fossil-comment ratchets in `scripts/rust-lint-budget.json`. Fix new findings in source, never raise the budget, and run `pnpm lint:rust-budget` to record lower counts.
- **PR discipline.** Keep every PR (`feat`, `fix` or `refactor`) within `≤ 600–800` `+insertions` unless an explicit split is impossible. Land a multi-proposal specification as stacked or dependent PRs, one proposal each. Sequence shared abstractions before consumers, and keep every crate's `Cargo.toml` dependencies and `tokio` features minimal to what it uses.
- **Code comments.** Default to zero comments; express intent through types, naming, assertions and tests. Only five categories are allowed in executable source and test code:
  1. **Legal/license and immutable migration headers** (SPDX/copyright headers and append-only `crates/foreman-store/migrations/*.sql` comments — never edit existing migration SQL).
  2. **Verified external constraints** forced by an OS/kernel, filesystem, dependency, vendor or protocol that code cannot reshape (e.g., macOS APFS `clonefile`, `LOCAL_PEERCRED`, BSD `chmod --`, `P_SUGID`/`EVFILT_PROC`, GitHub API quirks, or sound `// SAFETY:` proofs on unavoidable `unsafe` FFI).
  3. **Unavoidable compiler, runtime or formatter directives** (`#[cfg(...)]`, shebangs, genuinely unavoidable `#[rustfmt::skip]`). Fix the root cause instead of adding `#[allow(...)]` or linter suppressions.
  4. **Concise public API contracts** (`///`, `//!`, Clap `--help` docs, exported JSDoc) that state non-obvious invariants, preconditions or semantics beyond the symbol name and signature.
  5. **Issue or RFC links** for constraints the code cannot yet encode.

  Never commit narration on self-explanatory code or test steps, porting/migration fossils (`src/*.ts`, `packages/pair/bin/`, `Track 5A`, `Wave 4`, `migration_tracker.md`, orphaned review finding IDs like `C-11`/`H-1`), or prose papering over workarounds and ordering hacks.

- `contract/` is self-contained and holds the specification, JSON schemas, fixtures and examples; nothing in `contract/` depends on `crates/` or `scripts/`.
- Pair owns the review and implementation lifecycle: `crates/pair-cli` is the native binary, and `packages/pair/` is self-contained with its skills, host adapters and JSON schemas (no imports outside `packages/pair/`). Foreman owns admission and supervision and reaches Pair through the installed plugin, native `pair` binary, and `PAIR_LAUNCHER_FILE`, never by importing `packages/`. The one exception is `foreman-reviewerd`, which embeds `packages/pair/skills/review-rubric.md` at build time. Host adapters own host syntax. Verbatim imports change only with an updated `packages/pair/PROVENANCE.md` row.
- `packages/workflow` is self-contained. Each `skills/<name>` folder must work when copied alone, with no links or imports outside it and no reliance on AGENTS.md, cases or sibling folders. The exception is `develop-product`: distribution generation embeds its `stages/` from the stage skills (`scripts/distribution/stages.ts`), so the distributed folder is copyable alone and the checkout folder is not. Verbatim imports change only with an updated `packages/workflow/PROVENANCE.md` row. Foreman never imports it.
- **A contract change** updates `CONTRACT.md`, the schema, `crates/foreman-contract/src/lint/mod.rs` and at least one fixture together. The tests fail if a rule is undocumented or unexercised. A change that makes a conforming repository fail lint needs a new contract version (§10).
- Rules and planners are pure functions over a `Snapshot` (`crates/foreman-contract/src/snapshot.rs`). Only `crates/foreman-github` talks to GitHub. Tests never touch the network: use fixtures, or snapshots built in the test.
- CLI output has a human form and `--json`. Exit status is 0 on success, 1 on findings, 2 on usage or runtime failure.

## Tests

Tests stop a later change from breaking a critical path. A test that restates the implementation, a prompt or a document costs every later change and protects nothing. [docs/testing.md](docs/testing.md) has the patterns to reuse.

- **Critical paths** (for [contract §6.1](contract/CONTRACT.md#61-required-sections)):
  - contract and lint (`contract/`, `crates/foreman-contract/src/lint/`);
  - state and planning (`crates/foreman-contract/src/snapshot.rs`, `crates/foreman-contract/src/planner/`, `crates/foreman-contract/src/goal.rs`);
  - admission, launch and supervision (`crates/foremand/`, `crates/foreman-runtime/`);
  - local state: SQLite store, journal, events, leases and atomic writes (`crates/foreman-store/`);
  - GitHub reads and writes (`crates/foreman-github/`, `crates/foremand/src/sync.rs`, `crates/foremand/src/tracker_write.rs`);
  - health and release gating (`crates/foreman-contract/src/health/`);
  - the lane security boundary (`crates/foreman-brokerd/`, `crates/foreman-relayd/`, `crates/foreman-reviewerd/`, `crates/foreman-qad/`, `crates/foreman-diagd/`, `crates/foreman-runtime/src/seatbelt.rs`);
  - the CLI contract (`crates/foreman-cli/`, versioned `--json` output, exit codes);
  - Pair's merge lifecycle (`crates/pair-cli/`) and Workflow's publication (`packages/workflow/`).
- **When a test is required.** A change to a critical path adds or extends a test that fails without the change, and a fix reproduces the reported failure. Elsewhere, add a test only for logic that is easy to get wrong. Docs, skill and prompt prose, templates, help text and configuration get none.

- **Test at the highest stable boundary.** In order of preference:
  - a pure function over a `Snapshot` or plain data;
  - an in-process daemon/handler test with injected fakes (`crates/foremand/tests/`, `crates/foreman-test-support/`);
  - one CLI process per mechanism, for exit codes and stdout/stderr.

  Use real child processes, signals, pipes or lock files only when that interaction is the behaviour under test, and list serial Node test files in `test/support/serial-files.json`.

- **Assert behaviour.** Do not assert:
  - sentences in skills, references, prompts, templates or docs;
  - human-readable text that `docs/` does not document;
  - call order or counts on fakes, unless the order or count is the behaviour (read before write, one write, no retry);
  - private helpers exported only for a test.

  Mechanical consistency checks stay. Every command, flag, event, JSON field and parsed marker that prose names must exist, and links must resolve.

- **No real time, no host assumptions.** Never wait on a fixed sleep or a wall-clock deadline. Inject the clock, the sleep or a gate instead. Derive dates from the injected clock, never from a fixed literal checked against the real one. Do not assume a pid is dead or free, that tests do not run as root, or what a process is called. Tests run on macOS and Linux.
- **Extend before adding.** Add a row to the nearest table-driven test before writing a new `test()`. One behaviour gets one test, and its variants are rows. A regression test goes beside the tests for its behaviour and is named for that behaviour.
- **Keep the shared suite fast.** A new shared test should finish well under a second. If one cannot, say why in the PR body.
- **Delete what a change makes obsolete.** In the same PR, delete or rewrite tests of removed behaviour, superseded wording or repeated cases, and list them in the PR body. Never delete or weaken a test of a critical path's current behaviour to make a change pass.

## Delivery and anti-spiral guardrails

- **Live blockers.** Ship the smallest fix and rerun the failing command
  on the affected host. Verify it succeeds before refactoring or hardening.
- **Known limits.** Record genuine gaps briefly in the PR's `Known limits`.
  File draft issues only when asked. Follow-up PRs for those gaps require
  explicit founder approval.
- **Review.** Freeze scope once reviewers approve. Every subsequent commit
  resets approval. Merge only the exact head commit reviewers approved.
- **Review fixes.** Reshape the existing boundary or parameterize existing
  functions; never clone twin APIs (`*_checked`, `*_if`, `*_with_derived_*`).
  At Round 2, Stop-and-Simplify when the same subsystem or file attracts
  consecutive blocking findings or a fix regresses a sibling invariant: stop
  patching and simplify the shared boundary first. From Round 3, never run a
  targeted-only `hc` re-review without auditing cumulative diff growth and
  duplication.
- **CI flakes.** If a failure passes on rerun and cannot be reproduced
  locally, get founder sign-off before fixing it forward.
- **Rust builds.** Before reporting success, verify that `cargo` from the
  toolchain pinned in `rust-toolchain.toml` actually ran the build and
  exited successfully.

## Changes and checks

- Fetch, then branch from the latest remote default in a dedicated `.worktrees/` worktree. Name the branch `<type>/<issue>-<slug>`. Check linked issues and open PRs for overlap, and record dependencies. Sign commits; never add a Claude co-author trailer or a "Generated with" footer. Preserve other sessions' work.
- Release automation on `main` maintains `CHANGELOG.md` and the package version. Lanes never bump versions, edit `CHANGELOG.md`, tag or publish. The `Conventional PR title` check enforces PR titles, which decide the release bump.
- The PR title is a Conventional Commit (`feat(planner): …`). The body contains `Closes #N`; `Refs` does not link. It also records decisions and validation.
- Before every push of a PR, run `pnpm format`, `pnpm lint:code`, `pnpm typecheck` and `pnpm test:changed`. It runs the test files the branch adds or edits against `origin/main`, any test files passed after the base (`pnpm test:changed origin/main <files>`), the path-triggered inventory tests (for `skills/`, `packages/pair/`, `packages/workflow/`, `contract/`, `crates/`, `scripts/distribution/`, `scripts/release.ts`, `scripts/packaging/`, `scripts/check-rust-invariants.ts`, `scripts/rust-source-ratchets.ts`, `scripts/rust-test-selection.ts`, `scripts/test-rust-changed.ts`, `packaging/`, `.github/workflows/release-binaries.yml`, `docs/`, `README.md`, `AGENTS.md`, and `test/`), every repo test that directly imports a changed file under `test/support/`, and the repository-wide invariant tests (`test/docs.test.ts`, `test/workspace.test.ts`, `test/coordinator-enforcers.test.ts`, `test/skill.test.ts`), each suite with its own runner and serial list. Run no other Node test and never the full suite or `pnpm check`: the `check` on `main` runs every suite. The exception is `pnpm test:hosts`, which distribution and host adapter changes still run locally because CI does not. Branches touching `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`, `clippy.toml`, `rust-toolchain.toml`, `.node-version`, `crates/`, `contract/`, `docs/unattended.md`, `packages/pair/skills/review-rubric.md`, `packages/pair/config.schema.json`, `packages/pair/qa-assessment.schema.json`, `scripts/check-rust-invariants.ts`, `scripts/rust-source-ratchets.ts`, `scripts/rust-lint-budget.json`, `scripts/qa/`, `scripts/launchd/` or `test/fixtures/state/` also run `pnpm verify:formal:drift`, `cargo metadata --locked --format-version=1 >/dev/null`, `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `node scripts/check-rust-invariants.ts` and `pnpm test:rust:changed` before every push; `pnpm test:rust:changed` computes the reverse-dependency closure from `cargo metadata`, narrows standalone integration test-only edits to their affected test targets, and fails closed to the package or `cargo test --locked --workspace` on unproven ownership, non-Rust fixtures, workspace-wide config, or unmapped changes (while `check` on `main` still runs the full workspace suite). A review-fix push runs `pnpm test:changed <last pushed head>` and, when Rust paths changed since that push, `pnpm verify:formal:drift` and `pnpm test:rust:changed <last pushed head>` alongside the workspace-wide Rust static checks. A rebase push runs only the static checks and any test file its conflict resolution edited. A failure in a test the branch does not add, edit or name is not the lane's: name it in the PR body, do not rerun or investigate it, and carry on; the `check` on `main` reports it. A failure in a test the branch adds or edits, or one a review finding names, is the lane's own. Per [contract §6.1](contract/CONTRACT.md#61-required-sections), Done when names observable behaviours and any critical paths the repository defines. A fix shows the reported failure reproduced on the old code; items do not prescribe test files, cases, counts, fixtures or message wording unless that wording is documented behaviour.
- **Build slots.** Sessions on one Mac share its cores. Run `node scripts/check-rust-invariants.ts`, `pnpm test:rust:changed`, and every workspace-wide Cargo command that compiles (such as `build`, `check`, `clippy` or `test`) as `foreman exec --slot build --wait-timeout-ms 600000 -- <command>`, one command per slot and one at a time per session. The wait counts towards your shell tool's time limit. Run a check directly only if `foreman` is not installed or `foreman exec` reports `failed to connect to Unix socket`. `concurrency_limit` is never a reason to skip the slot: try again while other builds hold the slots, and report the refusal if it persists.
- Add `changes/<issue>-<slug>.md` to each issue-closing PR, using the branch name without its type. Follow `changes/README.md`.
- **Merging.** `main` requires `Pair review` and `Conventional PR title`. The `check` on `main` is observable and advisory: a red `check` stops no admission and requires no p0 Bug. Releases are cut on demand from a green `main` commit. The implementing session arms squash auto-merge (`gh pr merge --auto --squash`) on its own PR; GitHub merges once both PR gates pass on the head.
  - Disarm only before handing back open findings or a failing check.
  - Never disarm to rebase. Rebase only on a GitHub-reported conflict, or when the coordinator names a dependency PR.
  - `main` does not require an up-to-date branch.
  - Exception: `hc-coordinator` runs use that skill's `admin` policy. The founder has made this the standing choice for every run, so setup does not ask for a merge policy. Once every reviewer passes the same commit, the coordinator merges exactly that commit with administrator rights. It arms no auto-merge and does not wait for `Pair review`. All other rules for PRs still apply.
  - Exception: a documentation-only RFC PR (`docs/rfcs/`, its index entry and its change fragment) opened from `foreman-investigate` in RFC mode, by default or with `--rfc`. The founder reviews and merges it, and the session never merges it or arms auto-merge, unless the RFC is `Verified (findings and proposals)` and either the founder approved a displayed full bundle, or an opt-in `--auto` run passed all five [pre-write entry gates](skills/foreman-investigate/references/rfc-verify.md#check-the-entry-gates) and the worktree deterministic RFC [hygiene landing gate](skills/foreman-investigate/references/rfc-handoff.md#open-the-documentation-pr), and the committed RFC still matches the digest that passed it. Then the session runs Pair review, arms head-locked auto-merge once repository, Pair and host policy and the enforced protections are confirmed, and cleans up after verifying the merge. RFC-PR-only approvals, unverified exceptions, same-family verification, unavailable automation and a missing deterministic RFC hygiene check keep the founder merge. This is a standing rule.
- **Scope.** Implement exactly the issue's scope. Report non-blocking out-of-scope findings in result `findings`; filing follows [Follow-ups, not scope creep](skills/foreman-coordinator/references/playbook-follow-ups-not-scope-creep.md#follow-ups-not-scope-creep). Stop and ask if the change needs scope the issue does not name. Regressions the change itself causes are in scope.
- **This repository's tracker follows the foreman contract.** Every issue you file gets:
  - a type, an `area:` label, a `priority:` label and a milestone;
  - a `spec:` label for agent work;
  - the sections `## Goal`, `## Done when` (a task list), `## Out of scope` and `## Choices made` (design, interfaces and behaviour, not test-case lists);
  - dependencies as native blocked-by, and parents as native sub-issues.

  Check with `foreman lint vulcancodehq/foreman`.

- Record decisions and corrections in the issue body, never as comments: `### Decision needed, YYYY-MM-DD`, then `### Decision, YYYY-MM-DD (<who>)`, and `### Resolved by #N`.
- After an armed auto-merge lands, remove the clean task worktree and merged branch, fetch/prune, and fast-forward the original checkout when safe. If the PR stays open, keep its worktree and report where it is.
- When behaviour changes, update the matching `docs/` page (or the contract). Keep this file concise.
