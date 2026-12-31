# Scheduled Post-Change Observation Checks in Foreman

**Status**: Verified (findings and proposals) (`2026-12-31`, commit `582eb8ce`)
**Context**: Single-founder Foreman v2 Rust control plane (`foreman-cli`, `foremand`, `foreman-coordinatord`, isolated `SudoJudge`, and multi-host skills for Claude Code, Codex, and Antigravity). Managed repositories are supervised across an interactive founder workstation and an always-on unattended coordinator host (`foremand` + `foreman-coordinatord` + isolated judge account, zero inbound ports, one-way telemetry boundary where applicable). Contract v2, zero-Tokio `foreman-cli` (`<5 ms` startup, `<8 MiB` RSS), `ring` cryptography, fixed-schema Telegram notifications, and full-tree public mirroring.

---

## 1. Summary

After merging operational, schema, or performance changes, founders routinely owe time-bounded, one-shot production follow-ups: verifying that a newly scheduled job skips on the expected day, confirming a slow step stayed within budget on the next run, checking an open `needs: human` verification checklist item once a live window closes, or firing a dated reminder for a long-horizon backtest. Today those checks live outside Foreman in ad-hoc reminders, manual calendar notes, or unstructured checklist comments.

This RFC specifies **scheduled post-change observation checks** in Foreman v2 across five incremental leaves:

1. **Single permanent GitHub anchor (`observations_issue`, zero new contract label):** Add an optional `observations_issue: <N>` key to `.github/foreman.yml` (sibling to `control_issue`, preserving Contract v2 compatibility). All canonical signed schedules, cancellations, and fixed-schema results live on that single pinned anchor issue, with an optional signed `target_issue` pointer that posts a linked summary comment onto an existing human verification issue while leaving human checklists and closure to the founder (`on_pass: comment_issue` only in V1).
2. **Cryptographic founder trust (Ed25519 via `ring`):** Because `foremand` publishes via its control-plane GitHub App (`<app>[bot]`), human-login heuristics cannot authenticate Foreman's own writes and comment bodies can be edited. Instead, the workstation signs a canonical single-line payload inside the comment marker with a founder-held Ed25519 private key (`~/.config/foreman/check-signing.key`, mode `0600`); `coordinatord.yml` pins the public verification key, and both `foreman-coordinatord` (on admission) and `foremand` (before any GitHub write) verify the signature.
3. **Two-request comment polling & local read RPC:** Page-1 `ETag` caching on ascending issue comments goes blind past 100 comments. `foreman-coordinatord` polls via a conditional issue read (`get_conditional` on `GET /repos/{repo}/issues/{N}`, `304` = idle) followed on `200` by `get_paginated` on `issues/{N}/comments?since=<watermark - 60s>` backed by durable watermarks and seen comment IDs in SQLite (`migrations/0201_scheduled_checks.sql`), plus startup and daily full bounded scans that fail closed on truncation. On the interactive workstation, `foreman check list` and `foreman check show` read through a local `foremand` RPC so `foreman-cli` remains zero-Tokio.
4. **Deterministic core, closed read-only probes, and isolated `SudoJudge`:** Unattended LLM-authored shell scripts are rejected. Checks bind strictly to three typed read-only probes (`reminder`, `github`, and `telemetry` via a fixed allowlisted host-bridge view endpoint — zero arbitrary PromQL or shell execution), enforce deterministic `ready_when` (target execution window, deployed-at-start verification, and sample freshness) and deterministic assertions, and invoke `SudoJudge` (`JudgeRole::ObservationJudge`) only when `judge_mode: always` is declared, charged exclusively to `max_daily_check_wakes` (never `max_wakes_per_issue`). All Telegram alerts stay fixed-schema (`check_*` statuses reusing existing `issue` and `head_sha` fields only).
5. **Opt-in crash-safe failure filing & `/foreman schedule` workflow:** Core execution defaults to notify-and-comment-only (`checks.allow_issue_filing: false`). Opt-in `on_fail: file_issue` (requiring both a founder-signed spec and host opt-in) ships in its own leaf with 1-poll confirmation reread, atomic pre-POST `(repo, check_id)` filing-intent claims, closed-issue deduplication reconciliation (`<!-- foreman-check-dedup:<id> -->`), independent per-destination delivery tracking, and de-confliction against existing open regression/anomaly issues. A new `schedule` route (`skills/foreman-schedule/SKILL.md`) lets founders author, validate, review, and publish signed checks interactively while leaving the existing `verify` route untouched.

---

## 2. How It Works Today (`582eb8ce`)

- **Contract vocabulary, config, and permanent-issue exemptions:**
  - `crates/foreman-contract/src/vocab.rs` (`FOREMAN_LABELS`) drives both allowed and required repository labels; `crates/foreman-contract/src/lint/mod.rs` raises repo-level errors `label-undefined` when a vocabulary label is missing and `label-unknown` when an older binary encounters a new `foreman:`-prefixed label. Under `contract/CONTRACT.md` §10, any change that makes a conforming v2 repository fail lint requires a new contract version, and any repo-level error trips `trust_errors` in `crates/foreman-contract/src/planner/mod.rs`, halting ordinary lane admission and refinement.
  - `contract/schema/foreman-config.schema.json` is closed at root (`additionalProperties: false`) and enforced on every parse in `crates/foreman-contract/src/config.rs`. Optional keys may be added within Contract v2, provided all Foreman binaries are upgraded before a repository commits the new key to its default branch.
  - `control_issue` exemptions are currently wired through ~10 call sites taking a single `Option<u64>`: `crates/foreman-contract/src/config.rs`, `lint/mod.rs`, `planner/state.rs`, `planner/mod.rs`, `planner/stop.rs`, `goal.rs`, `crates/foremand/src/refine/next.rs`, `crates/foreman-coordinatord/src/engine.rs` and `scope.rs`, plus offline consumers in `packages/workflow/skills/publish-backlog/scripts/lib/{validate,projection}.mjs`.
  - `control-issue-missing` is a repository-level lint **error** because `control_issue` is the repository kill switch.
- **GitHub transport, comment reading, and publishing:**
  - `foreman-github` (`crates/foreman-github/src/client.rs`) exposes `get_paginated` (follows `Link` headers, preserves query params, returns a truncation flag, never conditional) and `get_conditional` (sends `If-None-Match` for one URL, returns decoded body without pagination headers).
  - `foremand`'s `GitHubGateway::issue_comments` (`crates/foremand/src/github_gateway/issues.rs`) decodes only `id` and `body` (omitting `updated_at` and publisher App identity). `foreman-coordinatord`'s reader (`crates/foreman-coordinatord/src/github.rs`) has no comment endpoint and reads issues unconditionally without `comments` or `updated_at`.
  - `foreman-cli` does not depend on `foreman-github` or Tokio (`crates/foreman-cli/Cargo.toml`) and satisfies strict startup (`<5 ms`) and RSS (`<8 MiB`) budgets.
  - `foremand` publishes through its control-plane GitHub App installation token (`<app>[bot]`), and `crates/foremand/src/tracker_ops/close.rs` refuses delegated closure of `needs: human` issues.
- **Coordinator execution, judge, notifications, and routes:**
  - `foreman-coordinatord` owns a single-repository supervision loop, its own SQLite database (`crates/foreman-coordinatord/migrations/0200_coordinator.sql`), `scope.rs` goal enforcement, an isolated `SudoJudge` (`crates/foreman-coordinatord/src/judge/sudo.rs`, zero GitHub/Telegram credentials), and a fixed-schema Telegram `Notifier` (`crates/foreman-coordinatord/src/notify.rs`).
  - `crates/foreman-cli/src/routes.rs` registers the existing route catalogue; `verify` is already assigned to `create-verification-recipe`. Native Foreman skills live under `skills/<name>/SKILL.md` (`Provider::Foreman("<name>")`), bundled by `scripts/packaging/native-release.ts` and installed across Claude Code, Codex, and Antigravity by `foreman skills install`.
  - `foreman measure` remains a separate formal performance-obligation workflow with its own store and two-ticket confirmation rules (`contract/CONTRACT.md`); scheduled observation checks do not alter or replace it.

---

## 3. Verified Findings & Architecture Decisions

### 3.1 Anchor model: Design B (`observations_issue`, zero new label)

Three GitHub transport models and four alternatives were evaluated independently across two verification rounds:

- **Adopted — Design B (single pinned `observations_issue`, no new vocabulary label, optional signed `target_issue`):**
  - Keeps Contract v2 intact without touching `FOREMAN_LABELS`, avoiding `label-undefined` breakage on existing repos and `label-unknown` halts on lagging hosts.
  - Avoids Foreman writing state into labels (preserving `contract/CONTRACT.md`'s rule that labels never supply state) and eliminates multi-check label-removal races.
  - Isolates high-volume observation comments from `control_issue` (the repository kill switch).
  - Supports both ad-hoc post-merge checks (anchor-only) and existing human verification issues (signed `target_issue` receives a linked summary comment).
  - Preserves a single replayable ledger visible from any workstation even after a target issue closes.
- **Rejected alternatives for V1:**
  - _Adding `foreman: check` to `FOREMAN_LABELS` (Design A):_ breaks every existing Contract v2 repository (`label-undefined`), halts lagging hosts (`label-unknown`), requires a Contract v3 bump, and introduces multi-check label-removal races.
  - _Reusing `control_issue` (Design C):_ couples high-volume observation writes to the repository kill switch (`control-issue-missing` halts all admission).
  - _GitHub Discussions:_ requires a new GraphQL client and new GitHub App permissions outside the fixed control-plane permission set (`docs/isolation.md`).
  - _Git-tracked spec files:_ clean for future lane-authored checks (so `0201_scheduled_checks.sql` reserves an `intake_source` column to allow default-branch spec files later as a second intake), but adds a full PR review cycle for ad-hoc checks and reminders and scatters results.
  - _PR comments + Check Runs:_ conflicts with the default-branch health lifecycle and fails fresh-workstation listing for non-PR reminders and verification issues.

### 3.2 Exemption plumbing, anchor validation, and rollout ordering

- Introduce a shared `ForemanConfig::exempt_issues()` helper in `crates/foreman-contract` and route all permanent non-work issue checks through it (`lint/mod.rs`, `planner/{state,mod,stop}.rs`, `goal.rs`, `foremand/refine/next.rs`, `foreman-coordinatord/{engine,scope}.rs`, and `publish-backlog` offline scripts), while keeping global pause (`foreman: paused`) strictly `control_issue`-only.
- Require `observations_issue` (when present) to be a positive integer distinct from `control_issue`, and require the exact anchor marker (`<!-- foreman: observations issue -->`) on the configured issue before exempting open work (never exempting by label or marker alone, preventing a mistyped number from hiding real backlog work). Recommend `foreman: hold` on the anchor issue as defense-in-depth.
- Emit `observations-issue-missing` as a lint **warning** (never an error), so closing or misconfiguring the observations anchor never stops ordinary lane admission. At runtime, a closed, locked, or mismatched anchor suspends new check admission and writes, raises one `check_needs_founder` alert, retains pending checks in SQLite, and resumes after repair + full rescan.
- Use `repo.config.observations_issue` as the single source of truth for the anchor issue number (no duplicate `checks.anchor_issue` key in `coordinatord.yml`).
- **Rollout gate:** Upgrade all Foreman binaries across workstations and unattended hosts before committing `observations_issue` to a managed repository's `.github/foreman.yml`, because older binaries reject unknown root config keys as `config-invalid`.
- **Coordinator scope authority:** Document signed observation checks as an explicit opt-in authority beside `GoalPolicy` in `crates/foreman-coordinatord/src/scope.rs`. A check may read and comment on `observations_issue`, and may comment on `target_issue` only when that number appears inside a verified signed record and is neither `control_issue`, `observations_issue`, nor a pull request.

### 3.3 Cryptographic founder trust & strict typed comment folding

- Canonical schedule and cancellation payloads (`op: "schedule" | "cancel"`, `repo`, `issue`, `check_id`, `not_before`, `deadline`, `target_issue`, full `spec` including `on_pass` / `on_fail` authority) are serialized as a single-line canonical payload inside the HTML comment marker (`<!-- foreman-check:v1 ... -->`) and signed with a founder-held Ed25519 private key (`ring`, stored at `~/.config/foreman/check-signing.key`, mode `0600`). Signing the canonical marker payload makes verification immune to GitHub newline or whitespace normalization.
- `coordinatord.yml` pins `checks.founder_public_key`. Both `foreman-coordinatord` (before admitting or executing a check) and `foremand` (before any GitHub write) verify the signature against the pinned public key, repository, anchor issue number, and unique `check_id`. Tampered comments, wrong-repo copies, replayed IDs, or guest-forged payloads fail closed.
- Admitted `check_id` records are immutable: subsequent edits to an admitted schedule comment are ignored and flagged rather than re-admitted, and cancellations are durable append-only records in SQLite so a deleted cancel comment cannot reactivate a check.
- Fixed-schema result comments (`<!-- foreman-check-result:v1 id=<id> ... -->`) carry only structured verdict and observed scalar metrics (never freeform model prose) and are accepted during history folding only when published by the expected GitHub App identity matching the schedule digest.

### 3.4 Bounded two-request comment polling & workstation read RPC

- Because GitHub returns issue comments oldest-first with no sort parameter, page-1 `ETag` caching stops detecting new comments once the anchor exceeds 100 comments (~50 checks).
- `foreman-coordinatord` uses a two-request polling loop backed by `foreman-github`:
  1. `get_conditional` on `GET /repos/{repo}/issues/{N}` (`304 Not Modified` costs zero primary rate limit and marks the poll idle).
  2. On `200 OK`, `get_paginated` on `issues/{N}/comments?since=<watermark - 60s>` (bounded by `MAX_PAGES`; any truncation fails closed and holds execution), persisting the highest GitHub `updated_at` watermark (never the local clock) and seen comment IDs in `0201_scheduled_checks.sql`.
  3. Because `since` does not report comment deletions, run one full bounded scan on startup and once per day (rejecting truncation).
- Add a strict typed comment decoder (`id`, `body`, `updated_at`, `performed_via_github_app`) shared between `foremand` and `foreman-coordinatord`.
- Expose M3-local `check.list` and `check.show` read RPCs on `foremand` so `foreman check list` and `foreman check show` fold anchor history without linking `foreman-github` or Tokio into `foreman-cli`.

### 3.5 Deterministic probes, `ready_when`, isolated `SudoJudge`, and fixed-schema notifications

- **Closed read-only probes:**
  - `reminder`: fires once `now >= not_before` (replaces brittle host-local reminder cron/launchd jobs).
  - `github`: reads PR, issue, check-run, or commit state via `foreman-github`.
  - `telemetry`: queries a fixed allowlisted read-only snapshot endpoint configured in `coordinatord.yml` (`checks.telemetry_snapshot_url`, e.g., `GET /telemetry/snapshot?view=<view>`), with strict response size and sample freshness caps — no arbitrary query languages, no window parameters, and no outbound network expansion.
- **Deterministic `ready_when` and assertions:** Code — never the judge — verifies that (a) the target execution finished with `finish_ts >= not_before` (or matches the expected `data_day`), (b) any required deployment commit or timestamp was live **before `start_ts`**, and (c) telemetry sample freshness holds. Checks past `deadline` (including after coordinator downtime) transition cleanly to `expired` without running probes.
- **Two judge modes (`never` | `always`):**
  - `never` (default): evaluated purely deterministically in Rust (`0` LLM tokens).
  - `always`: invokes `SudoJudge` (`JudgeRole::ObservationJudge`, strict JSON verdict schema) for comparative interpretation only. Wakes reserve against a dedicated `max_daily_check_wakes` budget (never consuming `max_wakes_per_issue`) while sharing the single-judge busy guard, global daily cap, timeout, and `circuit_breaker`. The judge can never overturn a failed deterministic assertion or turn missing/stale data into `pass`.
- **Target issue updates (`on_pass: comment_issue` only in V1):** Defer `comment_and_close` from V1 because a single passing check cannot prove an unstructured `needs: human` checklist is finished and `tracker_ops/close.rs` refuses delegated closure of `needs: human` issues. Track canonical anchor comment delivery and optional `target_issue` summary delivery independently in SQLite so a timeout on one never duplicates the other.
- **Fixed-schema Telegram notifications:** Keep all alerts inside `foreman-coordinatord`'s `Notifier` using a closed set of new statuses (`check_passed`, `check_failed_filed`, `check_needs_founder`, `check_reminder`, `check_expired`, `check_inconclusive`) and existing `issue` and `head_sha` fields only — zero freeform check IDs, repository names, or model prose. Expose rich per-check diagnostics in `foreman-coordinatord inspect` and `health.json`.

### 3.6 Opt-in crash-safe failure filing (`on_fail: file_issue`)

- Ships in its own leaf behind two explicit gates: the founder-signed check spec specifies `on_fail: file_issue` **and** `coordinatord.yml` sets `checks.allow_issue_filing: true` (default `false` / `notify_only` so initial rollouts soak safely).
- Documented explicitly in `contract/CONTRACT.md` as scoped per-check filing authority (independent of `foreman measure`).
- Before filing a telemetry failure, require 1 confirmation re-read on the next poll (`0` model calls).
- Before `POST /issues`, atomically claim a unique `(repo, check_id)` filing-intent row in `0201_scheduled_checks.sql`, persist the returned issue number immediately, and on crash/timeout reconcile against open **and closed** issues carrying `<!-- foreman-check-dedup:<id> -->`; hold as `filing_uncertain` (`check_needs_founder`) if unresolved rather than blindly re-POSTing.
- When an existing open anomaly or regression Bug already matches the same failure key, link that issue in the canonical result comment instead of filing a duplicate Bug.

---

## 4. Phased Delivery Plan (5 Leaves)

The implementation splits cleanly into five scoped leaves under one Foreman Epic, with explicit data/interface blockers only where required:

1. **Leaf 1 (`area: contract`, `Feature`) — Optional `observations_issue` config, `exempt_issues()` helper, and `foreman-check:v1` / `foreman-check-result:v1` schemas:**
   - Add `observations_issue` to `contract/schema/foreman-config.schema.json`, `crates/foreman-contract/src/config.rs` (including `explain` rows), `contract/CONTRACT.md`, `contract/fixtures/`, and offline `packages/workflow/skills/publish-backlog/scripts/lib/{validate,projection}.mjs`.
   - Extract `ForemanConfig::exempt_issues()` and migrate all `control_issue` exemption call sites (keeping global pause `control_issue`-only), enforce anchor marker verification, and add warning-level `observations-issue-missing` lint rule + `foreman-check:v1` / `foreman-check-result:v1` schemas and validation helpers.
2. **Leaf 2 (`area: coordinator`, `Feature`, blocked by Leaf 1) — Ed25519 check signing (`ring`), `foreman check` CLI, and `foremand` read/record RPCs:**
   - Implement canonical payload serialization and Ed25519 keygen/sign/verify helpers using `ring`.
   - Add `foreman check {keygen,validate,schedule,cancel,list,show}` (`--dry-run` default, zero Tokio in `foreman-cli`, `<5 ms` startup, `<8 MiB` RSS) with strict typed comment decoding (`id`, `body`, `updated_at`, `performed_via_github_app`).
   - Add local `foremand` read RPCs (`check.list`, `check.show`) and write RPC (`check.record_outcome`) with signature re-verification, fixed-schema anchor result posting, and `on_pass: comment_issue` target summary posting (refusing `control_issue`, `observations_issue`, and PRs as `target_issue`).
3. **Leaf 3 (`area: coordinator`, `Feature`, blocked by Leaf 2) — `foreman-coordinatord` observation loop, two-request comment poller, probes, and `SudoJudge`:**
   - Add `crates/foreman-coordinatord/migrations/0201_scheduled_checks.sql` (including `intake_source` for future default-branch spec-file intake, durable watermarks, seen comment IDs, cancellations, and per-destination delivery state) and optional `checks:` config block in `coordinatord.yml` (using `repo.config.observations_issue` as single anchor source).
   - Implement the two-request comment poller (`get_conditional` on issue + `get_paginated` on `comments?since=` + startup/daily full bounded scans, failing closed on truncation), signed-check scope authority outside `GoalPolicy`, closed read-only probes (`reminder`, `github`, `telemetry`), deterministic `ready_when` & assertions, `JudgeRole::ObservationJudge` under `max_daily_check_wakes`, fixed-schema `check_*` Telegram alerts, and `inspect` / `health.json` reporting (defaulting to notify/comment-only).
4. **Leaf 4 (`area: coordinator`, `Feature`, blocked by Leaf 3) — Opt-in crash-safe failure issue filing for founder-signed checks:**
   - Implement `on_fail: file_issue` gated by both founder signature and `checks.allow_issue_filing: true`, reusing `tracker_ops/create.rs` validation.
   - Enforce 1-poll confirmation reread on telemetry failures, atomic pre-POST `(repo, check_id)` filing-intent claim, crash/timeout reconciliation against open and closed issues via `<!-- foreman-check-dedup:<id> -->` (holding as `check_needs_founder` when uncertain), independent per-destination delivery tracking, and de-confliction against matching open regression/anomaly Bugs.
5. **Leaf 5 (`area: docs`, `Feature`, blocked by Leaf 2; parallel with Leaves 3 & 4) — `/foreman schedule` route and `skills/foreman-schedule/SKILL.md` native skill:**
   - Register route id `schedule` (`Provider::Foreman("foreman-schedule")`) in `crates/foreman-cli/src/routes.rs` without altering `verify`.
   - Author `skills/foreman-schedule/SKILL.md` (argument handling via `foreman context`, splitting distinct due dates, binding allowlisted probes and baselines, offline validation, founder confirmation table before `--publish`), extend `test/entry-skill.test.ts` and route/skill tests, verify native installation across Claude Code, Codex, and Antigravity, and update `docs/commands.md`, `docs/skills.md`, and `docs/setup.md`.

---

## 5. Non-Goals & Deferred Work

- **Arbitrary shell scripts or arbitrary PromQL from unattended hosts:** permanently out of scope; telemetry probes stay bound to fixed allowlisted views exposed by the host monitoring bridge.
- **`on_pass: comment_and_close` on `needs: human` issues:** deferred from V1. Any future implementation must require a signed `target_body_sha256` matching the live issue revision plus an explicit contract close mode.
- **Anchor rollover automation:** unnecessary at expected volume thanks to `since` cursoring; rotating `observations_issue` to a fresh issue is a manual config change and signed records bind `issue` so nothing replays across threads.
- **Default-branch spec-file intake for lane-authored checks:** deferred from V1; `0201_scheduled_checks.sql` reserves `intake_source` so it can be added later without schema churn.
- **Consumer-repository telemetry exporters and host bridge endpoints:** owned by each managed repository's own tracker and policy; Foreman consumes only the generic fixed-view snapshot contract.
