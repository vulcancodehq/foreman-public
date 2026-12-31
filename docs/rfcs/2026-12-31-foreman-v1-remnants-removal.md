# Foreman v1 Remnants Audit & Removal Plan

**Status**: Verified (findings and proposals) (`2026-12-31`, commit `34dc57b9`)
**Epic**: [#2309](https://github.com/vulcancodehq/foreman/issues/2309)
**Context**: Local macOS/Linux Rust control plane (`foremand`, 5 isolated security sidecars, `foreman`/`pair` CLIs) and portable Pair/workflow distribution for Foreman v2 (`0.340.0`). Foreman v1 (contract v1 and the legacy Node/TS runtime) is completely deprecated and obsolete; removals must be non-breaking for active v2 hosts, tracked contract-2 repositories, and active v2 workflows.

---

## 1. Summary

The legacy TypeScript/Node runtime (`src/*.ts`, `packages/pair/bin/`, `scripts/eval/`, npm `@vulcancodehq/foreman` publishing) is already deleted and protected by active source/distribution ratchets. Two independent high-effort verifiers (`gpt-6.3-astra` and `claude-fable-5-2`) audited all remaining v1 references at commit `34dc57b9` and converged on **four small, non-breaking PRs**:

1. **PR 1 ([#2311](https://github.com/vulcancodehq/foreman/issues/2311), Recommended Step 1):** Delete 7 dead v1 JSON-ledger schema definitions (`571` lines) and their orphaned JavaScript `Date.parse` timestamp validator, and clean stale v1 documentation (`docs/eval.md`, phantom `lane.json` / `foreman migrate` / `@vulcancodehq/foreman` / JS `decisions()` prose).
2. **PR 2 ([#2312](https://github.com/vulcancodehq/foreman/issues/2312)):** Remove v1 `format: 1` (`agent-plugins`) and legacy npm `.tgz` rollback branches from `scripts/distribution/install.mjs` (while preserving recent v2-to-v2 previous-release compatibility used by `foreman upgrade`), and trim `docs/source-ownership.md`.
3. **PR 3 ([#2310](https://github.com/vulcancodehq/foreman/issues/2310)):** Remove retired v1 host/CLI shims (`git-remote-foreman-relay` JS wrapper cleanup, `relayd` `_legacy_git_base_url`, `FOREMAN_DAEMON_SOCKET` alias, and the 4-key `LEGACY_KEYS` retirement message).
4. **PR 4 ([#2313](https://github.com/vulcancodehq/foreman/issues/2313)):** Remove the special-case `contract: 1` migration diagnostic (keeping generic rejection and the negative test fixture) and remove deprecated `min_credits_usd: 0` from two macOS E2E fixtures.

Two categories from the initial draft were **intentionally retained** after independent verification proved removing them in place would break active v2 hosts or contract-2 invariants:

- **Deprecated `.github/foreman.yml` keys under contract 2** (`visual_qa.incremental_rounds`, `budget.github_defer_percent`, `implementer.fallbacks[].min_credits_usd`, `sweep`, `pair.*` role keys, free-text `run_surface`): removing `incremental_rounds` mutates `VisualQaPolicy`'s serialized JSON and invalidates existing Visual QA `policy_digest` attestations even for repositories that never set it; narrowing contract 2 violates `CONTRACT.md` §10 and `AGENTS.md` (and reverses `#2156`, merged `2026-12-29`).
- **Recent v2 Pair/sidecar config transition shims** (`IGNORED_KEYS` added `2026-12-30` in `#2256`, `leftover_role_keys` added `2026-12-21` in `#1905`): both are exposed in published `--json` surfaces and strict `foreman doctor`, and removing `IGNORED_KEYS` turns silently ignored keys into hard launch/resume failures.

---

## 2. How It Works Today (`34dc57b9`)

- **Runtime & packaging:** Native Rust workspace (`Cargo.toml` `0.340.0`, 26 crates), portable Pair plugins and workflow skills distributed via `scripts/distribution/generate.ts` + `install.mjs` (format-2 `release.json`), and native binaries distributed via tarballs and `packaging/homebrew/foreman.rb.tmpl`.
- **State store:** Control-plane and QA state live in SQLite (`crates/foreman-store`, `crates/foreman-qad/src/main.rs:221`, `crates/foreman-store/src/qa.rs:667-779`). The v1 JSON ledger files are gone, though 7 unused ledger `$defs` remain in `contract/schema/command-results.schema.json:4509-5079`.
- **Tracker contract:** `contract: 2` (`crates/foreman-contract/src/vocab.rs:4`), enforced by `foreman-contract` and required verbatim by `packages/workflow/skills/publish-backlog/scripts/lib/foreman.mjs:7,44,75-76`. Unported v1 config keys were explicitly retired in place under contract 2 in `changes/2156-retire-unported-v1-contract.md` (`2026-12-29`).
- **Upgrades:** `foreman upgrade` calls `install.mjs plan <host> --previous <dir> --json` for founder and lane accounts (`crates/foreman-cli/src/upgrade/plugins.rs:194-198`, `lane_accounts.rs:353`, `lane_pair.rs:357-359`), which invokes `verifyRelease(previous, true)`.

---

## 3. Verified Findings

### True v1 Remnants Safe to Remove

1. **Dead v1 JSON-ledger schema and JS timestamp validator (`571` lines + Rust parser):**
   - `contract/schema/command-results.schema.json:4509-5079` defines 7 unreferenced ledger `$defs`: `VisualQaLedgerAttempt`, `VisualQaRound`, `VisualQaReplay` (`4697-4742`), `VisualQaLedgerRow`, `VisualDefaultLedgerAttempt`, `VisualDefaultLedgerScenario`, and `VisualDefaultLedgerRow`. Zero production Rust callers exist.
   - All 9 `"format": "timestamp"` annotations live exclusively inside those 7 `$defs` (`4533-5017`). Removing them also frees `is_valid_timestamp`, `parse_iso8601_relaxed`, and `.with_format("timestamp", is_valid_timestamp)` in `crates/foreman-contract/src/schema.rs:107-176` (preserving `is_valid_calendar_date`, used by `crates/foreman-contract/src/refine/draft.rs:123,154`), plus the obsolete schema test in `crates/foreman-contract/tests/integration/contract_fixtures.rs:703-744`.
2. **Stale v1 documentation and phantom references:**
   - `docs/eval.md` (6-line retirement note for deleted TS `scripts/eval/`), linked from `docs/README.md:10` and `docs/development.md:17`.
   - `docs/source-ownership.md` (legacy `agent-plugins` / `skills` / npm GitHub Packages cutover and `--previous /legacy/release` guide), linked from `docs/README.md:14` and `docs/development.md:91`.
   - Phantom `lane.json` references (zero occurrences in `crates/`; reviewer issuer comes from broker ping at `crates/foreman-brokerd/src/server.rs:307`): `docs/architecture.md:21`, `docs/development.md:60`, `contract/CONTRACT.md:381`.
   - Phantom `foreman migrate` command and npm/JS-stack prose in `contract/CONTRACT.md`: `migrate` at `115`, `195`, `264` (plus unsupported `project-sync --config` at `264`); `@vulcancodehq/foreman` npm package at `238`; legacy JS `decisions()` API at `463`; v1 JSON-file `questions` array and obsolete reconcile promise at `507-509` (preserving the active term `local ledger` for SQLite findings at `503` and `730`); dead JSON-ledger / JS `Date.parse` paragraph at `728`.
   - Redundant v1 retirement notes: `docs/pilot/visual-assessment.md:9` and `docs/pilot/visual-qa-scenarios.md:243`.
3. **v1 `agent-plugins` format-1 and npm tarball cutover in `install.mjs`:**
   - `scripts/distribution/install.mjs` mixes four behaviors under `allowLegacy`: (a) `receipt.format === 1` (`agent-plugins` cutover, lines `170, 176, 237, 244, 278`), (b) `receipt.components.foreman.package` (npm `.tgz` rollback, lines `199-213`), (c) relaxed format-2 asset list / `bin/` for pre-`2026-12-12` releases (`101-126`), and (d) pre-`2026-12-13` pre-`agy` rollback (`277, 330-336`).
   - Only (a) and (b) are Foreman v1; (c) and (d) are recent v2-to-v2 upgrade compatibility paths invoked automatically by `foreman upgrade`.
4. **Retired v1 host and CLI shims in Rust:**
   - Retired Node.js credential relay detector/remover (`LEGACY_RELAY = "git-remote-foreman-relay"`, `LEGACY_MARKER = b"credential-relay/git-remote.js"`) in `crates/foreman-cli/src/lane_gh_wrapper.rs:26-28,89-107,210-270`.
   - Dropped `git_base_url` field (`_legacy_git_base_url`) in `crates/foreman-relayd/src/config.rs:54-55,229-236` (struct uses `deny_unknown_fields`; keep reviewer's separate active `git_base_url` in `foreman-reviewerd`).
   - `FOREMAN_DAEMON_SOCKET` legacy env alias in `crates/foreman-cli/src/rpc_client.rs:27-28,44-49,109`, `crates/pair-cli/src/rpc_client.rs:147-151`, `crates/foreman-e2e/tests/integration/support.rs:14`, `docs/commands.md:23`, and tests.
   - 4-key `LEGACY_KEYS` (`harness`, `model`, `effort`, `single_verify`) special retirement error string in `crates/foreman-host-config/src/pair_config.rs:34,125-128` (those keys already fail closed; removing the branch yields standard `unknown config key` with zero behavior break).
5. **Special-case `contract: 1` migration diagnostic and E2E fixture key:**
   - `crates/foreman-contract/src/config.rs:828-832` returns a v1-to-v2 migration hint; lines `833-838` immediately below already reject `contract: 1` cleanly. `contract/fixtures/contract-version-1.yml` asserts generic `config-invalid` and should be reworded and kept so the 67-fixture suite stays intact (`crates/foreman-contract/tests/integration/contract_fixtures.rs:54`).
   - `scripts/macos-e2e/lib/fixture.ts:24` and `scripts/macos-e2e/loopback/fixture-repository.ts:68` still emit deprecated `min_credits_usd: 0`.

### Retained Intentionally (Do Not Remove in This Wave)

- **Contract-2 deprecated config keys and `run_surface` free text:**
  - `visual_qa.incremental_rounds`: `VisualQaPolicy` derives `Serialize` without `skip_serializing_if` (`crates/foreman-contract/src/config.rs:240-252`), and `crates/foremand/src/ingress/visual_qa.rs:493` hashes `serde_json::to_value(policy)` into `policy_digest`. Removing it breaks existing Visual QA attestations and default-branch check IDs even on repositories that never set it.
  - `budget.github_defer_percent` and `implementer.fallbacks[].min_credits_usd`: serialized in `foreman config --json` (`local_inspect/repo_config.rs:215-224`, `foremand/src/ops/repo_query.rs:145-153`), and explicitly retained under contract 2 in `#2156` (`2026-12-29`).
  - `sweep`, `pair.*_{model,effort}` (`pair-role-key-ignored`), and free-text `run_surface`: narrowing contract 2 in place violates `CONTRACT.md` §10 and `AGENTS.md:85`, while cutting `contract: 3` requires coordinated updates across `foreman-contract`, `packages/workflow` (`publish-backlog`), and every tracked repository for zero runtime benefit.
- **Recent v2 Pair/sidecar shims (not v1):**
  - `IGNORED_KEYS` (`crates/foreman-host-config/src/pair_config.rs:35-46`, updated `2026-12-30` in `#2256`) and `leftover_role_keys` (`#1905`, `2026-12-21`): removing `IGNORED_KEYS` breaks native launches/resumes on any host or repository file containing them; removing `leftover_role_keys` breaks published `--json` surfaces (`pair config show`, `pair ping`, `pair qa-ping`), breaks older `foreman doctor --strict`, and removes live file-corruption detection (`doctor/roles.rs:162-217`).
  - `packages/pair/config.schema.json` role keys: still referenced by `packages/pair/launcher.schema.json:8-10` and asserted in `contract_fixtures.rs:812-870`.
- **Active v2 features and protocols:**
  - `## Verification` PR-body fallback (`evidence.rs:145-157`, `merge_plan.rs:81-103`, `CONTRACT.md:477`) — active contract-2 merge rule.
  - Single-entry roles for `designer`, `reviewer`, `qa` in `/etc/foreman/roles.json` — actively written and required (`foreman-roles-helper/src/main.rs:115`).
  - Active v1 sub-formats (`formatVersion: 1` snapshot, IPC `v: 1`, capability tokens `v1.<payload>.<hmac>`, goal/scenario/checks/measure/decision/confirmation v1, `publish-backlog:v1`, `pair-qa-gate:v1`, `foreman-visual-attest:v1`, `foreman-pr-check:v1`, `foreman-performance:v1`, observability `schema_version: 1`, Seatbelt `(version 1)`).
  - Anti-regression ratchets (`scripts/rust-source-ratchets.ts`, `scripts/distribution/generate.ts:235`, `test/workspace.test.ts:146`, `host_sessions.py:328`, `drive.py:64`) and immutable historical records (`docs/design/`, `docs/rfcs/`, `PROVENANCE.md`, `CHANGELOG.md`, `changes/`, SQL migrations).
  - Early-v2 compatibility shims (`legacy_sockets.rs`, `BootJob::Legacy` in `rundir.rs`, direct skill link refresh in `skills.rs`, `run_migrations_with_legacy` in `foreman-store`, `LegacyEvaluated`, `legacy_policy`, `legacy_failed_gate`, unidentified `Decision needed, YYYY-MM-DD` questions).

---

## 4. Decisions

- **Settled (founder):** Foreman v1 (contract v1 and legacy Node/TS stack) is obsolete; remove everything from v1 that v2 does not touch, as long as removals are non-breaking for active v2 hosts, tracked repositories, and workflows.
- **No `contract: 3` bump:** Keep the already-ignored contract-2 keys accepted and ignored rather than paying a coordinated `contract: 3` migration across `foreman-contract`, `packages/workflow`, Visual QA digests, and tracked repositories for zero runtime savings.

---

## 5. Proposals (Ordered)

Every PR follows `AGENTS.md` pre-push checks: `pnpm format`, `pnpm lint:code`, `pnpm typecheck`, `pnpm test:changed` (plus `test/prose-consistency.test.ts` when editing schemas/contract), and for any PR touching `crates/` or `contract/`: `pnpm verify:formal:drift`, `cargo metadata --locked --format-version=1 >/dev/null`, `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `node scripts/check-rust-invariants.ts`, and `pnpm test:rust:changed` (under `foreman exec --slot build --wait-timeout-ms 600000 --` when `foremand` is running).

### PR 1 ([#2311](https://github.com/vulcancodehq/foreman/issues/2311)) — Remove Dead v1 JSON-Ledger Schema, Timestamp Validator & Stale v1 Docs

- **What changes:**
  - Delete all 7 dead JSON-ledger `$defs` (`VisualQaLedgerAttempt`, `VisualQaRound`, `VisualQaReplay`, `VisualQaLedgerRow`, `VisualDefaultLedgerAttempt`, `VisualDefaultLedgerScenario`, `VisualDefaultLedgerRow`) from `contract/schema/command-results.schema.json:4509-5079`.
  - Delete `is_valid_timestamp`, `parse_iso8601_relaxed`, `.with_format("timestamp", is_valid_timestamp)`, and unused `DateTime` import from `crates/foreman-contract/src/schema.rs` (preserving `is_valid_calendar_date`), and delete their obsolete test in `crates/foreman-contract/tests/integration/contract_fixtures.rs:703-744`.
  - Clean stale v1 prose in `contract/CONTRACT.md`: remove `migrate` (`115, 195, 264`) and unsupported `project-sync --config` (`264`), replace `@vulcancodehq/foreman` npm path (`238`), replace `lane.json` (`381`), drop legacy JS `decisions()` API sentence (`463`), replace JSON-file `questions` / obsolete reconcile text (`507-509`), and delete the dead JSON-ledger / JS `Date.parse` paragraph (`728`).
  - Fix `lane.json` / legacy-identity prose in `docs/architecture.md:21` and `docs/development.md:60`.
  - Delete `docs/eval.md` and remove its links in `docs/README.md:10` and `docs/development.md:17`. Trim redundant v1 retirement notes in `docs/pilot/visual-assessment.md:9` and `docs/pilot/visual-qa-scenarios.md:243`.
- **Expected effect:** Removes ~620 lines of dead schema, Rust, and doc code with zero breaking impact on v2 hosts or repositories.
- **Prerequisites / safety gates:** None.
- **Done when:** All `AGENTS.md` checks pass (including `pnpm test:changed origin/main test/prose-consistency.test.ts` and `pnpm test:rust:changed`); `command-results.schema.json` compiles cleanly with no dangling `$ref` or `timestamp` format references; `test/docs.test.ts` passes with zero broken links.

### PR 2 ([#2312](https://github.com/vulcancodehq/foreman/issues/2312)) — Remove v1 `agent-plugins` Format-1 & npm Cutover Shims from `install.mjs`

- **What changes:**
  - In `scripts/distribution/install.mjs`, remove `receipt.format === 1` handling (`170, 176, 237, 244, 278`) and `receipt.components.foreman.package` npm tarball rollback (`199-213`). Rename `allowLegacy` to reflect previous-release format-2 validation (`isPrevious`) and preserve relaxed previous-release format-2 asset validation (`101-126`) and pre-`agy` uninstall rollback (`277, 330-336`) so `foreman upgrade` continues working for existing v2 hosts.
  - Remove format-1 and npm tarball test fixtures from `test/distribution.test.ts` and `test/hosts/install.test.ts`, while keeping negative rejection tests for forbidden `bin/` assets on new releases and keeping pre-`agy` format-2 rollback coverage.
  - Trim legacy `--previous /legacy/release` and npm cutover instructions from `docs/source-ownership.md` while retaining current source ownership and provenance references.
- **Expected effect:** Eliminates the last distribution code and tests tied to pre-consolidation `agent-plugins` format-1 and npm `@vulcancodehq/foreman` releases without risking `foreman upgrade` regressions.
- **Prerequisites / safety gates:** Confirm no active host is still registered on a format-1 (`agent-plugins`) or npm-era release.
- **Done when:** `pnpm format`, `pnpm lint:code`, `pnpm typecheck`, `pnpm test:changed`, and local `pnpm test:hosts` pass; `install.mjs verify` rejects format-1 and npm-packaged receipts.

### PR 3 ([#2310](https://github.com/vulcancodehq/foreman/issues/2310)) — Remove Retired v1 Host/CLI Shims in Rust

- **What changes:**
  - Delete `LEGACY_RELAY`, `LEGACY_MARKER`, `is_retired_relay`, and `remove_retired_relay` from `crates/foreman-cli/src/lane_gh_wrapper.rs` and corresponding integration tests.
  - Delete `_legacy_git_base_url` from `crates/foreman-relayd/src/config.rs` and its unit test (preserving reviewer's active `git_base_url`).
  - Delete `FOREMAN_DAEMON_SOCKET` env alias from `crates/foreman-cli/src/rpc_client.rs`, `crates/pair-cli/src/rpc_client.rs`, `crates/foreman-e2e/tests/integration/support.rs:14`, `docs/commands.md:23`, and tests.
  - Delete the 4-key `LEGACY_KEYS` special retirement branch from `crates/foreman-host-config/src/pair_config.rs:34,125-128` (keys continue failing closed via `unknown config key`).
- **Expected effect:** Removes the last Node-era credential relay cleanup code, legacy relay config field, legacy socket env alias, and retired Pair v1 error special-casing.
- **Prerequisites / safety gates:** Confirm active hosts have no `~/.local/bin/git-remote-foreman-relay`, no `git_base_url` in `relayd.json`, and no `FOREMAN_DAEMON_SOCKET`-only launchd plists / shell profiles.
- **Done when:** All `AGENTS.md` Rust and Node checks pass.

### PR 4 ([#2313](https://github.com/vulcancodehq/foreman/issues/2313)) — Clean `contract: 1` Migration Diagnostic & E2E Fixture Noise

- **What changes:**
  - Remove the special-case `contract.as_u64() == Some(1)` branch in `crates/foreman-contract/src/config.rs:828-832` so `contract: 1` falls through to the generic unsupported-contract error (`833-838`).
  - Reword `contract/fixtures/contract-version-1.yml` description (keeping the fixture so the 67-fixture suite stays intact and continues asserting `config-invalid` for `contract: 1`) and trim the v1-to-v2 migration sentence in `contract/CONTRACT.md` §10 (`670`).
  - Remove deprecated `min_credits_usd: 0` from `scripts/macos-e2e/lib/fixture.ts:24` and `scripts/macos-e2e/loopback/fixture-repository.ts:68`.
- **Expected effect:** Removes the last `contract: 1` migration messaging and stops E2E fixtures from emitting a deprecated v1 key, without changing contract-2 acceptance or breaking any digest/schema.
- **Prerequisites / safety gates:** None (coordinates with `#2311` on `contract/CONTRACT.md` via Foreman's hotspot rules).
- **Done when:** All `AGENTS.md` Rust and Node checks pass, including the contract fixture suite.

---

## Appendix: Verification Summary

- **Pinned revision:** `34dc57b9`
- **Verifiers (Round 1; Round 2 skipped because every verified finding was adopted directly with no contested compromises):**
  - Verifier A: `codex` / `gpt-6.3-astra` (`high`)
  - Verifier B: `claude` / `claude-fable-5-2` (`high`)

| Topic                                                                                                           | Before Verification                                                                           | After Verification                                                                                                                                                                                                                                              | Source                                       |
| --------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------- |
| Contract-2 deprecated keys (`incremental_rounds`, `github_defer_percent`, `min_credits_usd`, `sweep`, `pair.*`) | Proposed removing them (Option A in-place vs Option B `contract: 3`)                          | **Withdrawn from v1 cleanup.** Removing `incremental_rounds` breaks Visual QA `policy_digest` (`visual_qa.rs:493`); narrowing contract 2 violates §10 and reverses `#2156`. Split out PR 4 (`#2313`) for `contract: 1` diagnostic + E2E `min_credits_usd` only. | Verifier A #1, #2, #11; Verifier B F7        |
| Pair `IGNORED_KEYS` and `leftover_role_keys`                                                                    | Proposed deleting both + doctor probe                                                         | **Deferred out of v1 cleanup.** Recent v2 transitions (`#2256`, `#1905`) with published `--json` surfaces and live strict-doctor file validation. Folded safe 4-key `LEGACY_KEYS` message removal into PR 3 (`#2310`).                                          | Verifier A #3, #4; Verifier B F1, F2, F4, F5 |
| `install.mjs` `allowLegacy`                                                                                     | Proposed stripping `allowLegacy` wholesale                                                    | **Scoped PR 2 (`#2312`)** to drop only `format: 1` and npm `.tgz` branches; keep previous-release format-2 asset list and pre-`agy` rollback used by `foreman upgrade`.                                                                                         | Verifier A #5; Verifier B F3                 |
| Dead JSON-ledger schema and docs                                                                                | Listed 6 `$defs` (~530 lines), missed `docs/development.md:17` link and `schema.rs` validator | **Expanded PR 1 (`#2311`)** to all 7 `$defs` (571 lines, including `VisualQaReplay`), `is_valid_timestamp`/`parse_iso8601_relaxed`, `docs/development.md:17`, `CONTRACT.md:238,264,509`, and full `AGENTS.md` checks.                                           | Verifier A #8, #9, #10; Verifier B F6        |
| Active v2 features misclassified                                                                                | Listed `## Verification` fallback and all single-entry roles as legacy                        | **Moved to Keep Untouched:** `## Verification` is an active contract-2 merge rule; single-entry roles are actively written for `designer`/`reviewer`/`qa`.                                                                                                      | Verifier A #6, #7                            |
