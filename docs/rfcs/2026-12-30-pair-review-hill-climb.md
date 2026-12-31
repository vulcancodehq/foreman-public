# `pair:review` Hill-Climb Plan: Telemetry Audit, Independent Verification & Specification

**Status**: Verified (findings and proposals) (`2026-12-30`, commit `911e003b`)
**Epic**: [#2286](https://github.com/vulcancodehq/foreman/issues/2286)
**Context**: Local single-operator macOS Foreman v2 orchestration system (`foreman-reviewerd`, `foremand`, `pair-cli`, `packages/pair/`) running autonomous and interactive implementer lanes across `vulcancodehq/foreman` and a private repository. Primary reviewer: `codex` / `gpt-6.3-astra` / `medium` (`review_mode: auto`, `split_min_lines: 600`, `max_rounds: 5`, `max_exchanges: 3`, `oscillation_hand_back_heads: 3`).

---

## 1. Summary

A 3.24-day telemetry window of `gpt-6.3-astra` reviews (264 completed reviews across 129 PRs) shows severe right-tail churn: **11 PRs (8.5%) consumed 34.1% of all review jobs (90/264), 42.4% of review time (75.5 min), and 23.0% of implementer lane time (8.8 h)**. Two independent high-effort verifiers (`claude-fable-5-2` and `gpt-6.3-astra`) audited all code paths and options against commit `911e003b` and converged on a four-PR hill-climb plan:

1. **PR 1 (Recommended Step 1):** Make `low` (P3) findings structurally non-blocking (`Approve` when no `medium+` findings remain) in-place using the existing `findings[]` array, filtering `open_findings` and discussion admission so mixed rounds also stop opening advisory work.
2. **PR 2:** Delete automatic whole-diff `BOUNDARY_AUDIT` reopening on `follow_up` (Option **2A Phase 1**, preserving whole-diff fallback on `ChangedRange::NotShown` and keeping `oscillation`/`bloat` hand-backs). Reject immediate structural R3+ `medium` demotion (Option **2B**).
3. **PR 3:** Collapse split mode from 3 concerns to **2 concerns** (`correctness` retaining the rubric's security/credential/isolation obligations + `compatibility` + upgraded 2-part `verifier`, Option **3B**), add schema-level **refusal detection at the common raw review boundary** (covering both single and split passes), keep **G1** risk-floor gating unchanged while isolating 3B, and run `--scope new_loop` in `single` mode under `auto` (without a cross-loop ledger).
4. **PR 4:** Tighten `review-rubric.md` proportionality and fail-closed heuristic rules on its own after PR 2's effect is measured. Drop the separate 9-field telemetry PR (existing `pair --json result` payloads already supply those metrics; record refusal failure classification directly in PR 3).

---

## 2. How It Works Today (`911e003b`)

- **Settlement & verdicts:** `crates/foreman-reviewerd/src/history.rs:425-529` (`open_findings`, `settle_review`) keeps `low` findings open until approval and returns `ReviewVerdict::Comment` when only `low` findings remain. `crates/foreman-reviewerd/src/store/panel.rs:172` maps `Comment` → `TrackHeadStatus::CommentOnly`, which `crates/foreman-reviewerd/src/panel_authority.rs:186-198` evaluates as `AggregateDecision::FailedClosed` (check conclusion `"failure"`, `merge_plan_refusal = "review-failed-closed"`). `crates/foreman-reviewerd/src/decision.rs:266-271` (`review_decision`) stops only on `Approve`, so `Comment` routes to `NextStep::ReReview` (or `HandBack` at cap). `crates/foreman-reviewerd/src/decision.rs:344-347` (`after_discussion`) and `crates/foreman-reviewerd/src/store/admission.rs:372-399` keep current-round `low` findings open and discussable.
- **Boundary audit reopening:** `crates/foreman-reviewerd/src/history.rs:310-322` (`prior_oscillation_heads`) returns `Some(2)` whenever two consecutive reviewed heads have any blocking finding in the same normalized file (`RecurrenceGranularity::File`), even after all earlier findings were resolved. `crates/foreman-reviewerd/src/history.rs:402-422` (`BoundaryAuditContext::due`) triggers on any recurrence or bloat (`+600` lines, or `+400` and `>= 50%` over `>= 2` whole-PR rounds). `crates/foreman-reviewerd/src/service/review_track.rs:441` attaches it, and `crates/foreman-reviewerd/src/prompt.rs:853-891` drops `"and do not reopen other code."` and injects `BOUNDARY_AUDIT` (`crates/foreman-reviewerd/src/prompt.rs:746`).
- **Split mode & refusal blind spot:** `crates/foreman-reviewerd/src/split.rs:87-116` selects `Split` under `auto` on human `complexity: high/xhigh`, any `risk_floors` (regardless of line count), or `changed_lines >= split_min_lines`. `crates/foreman-reviewerd/src/split.rs:152-175` spawns three parallel concern passes (`correctness`, `security`, `compatibility`) plus a candidate verifier when candidates > 0 (`crates/foreman-reviewerd/src/service/review_panel.rs:461-497`). Both single settlement (`crates/foreman-reviewerd/src/service/review_panel.rs:396-405`) and split aggregation (`crates/foreman-reviewerd/src/service/review_panel.rs:555-610`) ignore the model's raw `verdict` field.
- **`new_loop`:** Founder-only (`crates/foreman-reviewerd/src/service/review_panel.rs:77-80`); `crates/foreman-reviewerd/src/store/admission.rs:127-147` creates a fresh loop ID with empty history, and `crates/foreman-reviewerd/src/service/review_track.rs:255-263` selects mode identically to `Full`. Under `ReviewMode::Split` (mandatory split), `crates/foreman-reviewerd/src/panel_authority.rs:73-78` hashes `Concern::ALL` into `policy_rev` and `crates/foreman-reviewerd/src/store/panel.rs:153` requires split evidence in the loop.

---

## 3. Verified Findings

**Dataset (`2026-12-27T14:19Z` – `2026-12-30T20:03Z`, 3.24 days for Astra 6.3):**
929 exported telemetry records (`427 review_job` + `175 qa_assessment` + `164 lane_generation` + `163 refine_attempt`); 403 completed review/discussion jobs (`385 reviews` + `18 discussions`: `264 gpt-6.3-astra`, `114` pre-telemetry `model=null`, `7 gemini-4-neon`).

1. **`low` findings cause avoidable full-round churn (21 pure rounds + 32 mixed rounds):**
   - Astra emitted `73` `low` findings across `53` rounds (`47` test-style/wording, `19` comment-narration, `7` minor code; `90.4%` style/lint).
   - `21` pure `low`-only (`comment`) rounds forced extra edit → CI → push → review cycles (8% of all Astra reviews), and **21/21 (100%) approved on the immediate next round**. Another `32` mixed rounds kept `low` findings open alongside blockers.
2. **Automatic `BOUNDARY_AUDIT` reopening drives R3+ Hydra spirals (confounded by PR difficulty, yet clearly causal in summaries and cross-file spread):**
   - Across `100` Astra R2+ rounds that explicitly resolved all prior findings with zero re-raised findings (`60` at pos 2, `22` at pos 3, `9` at pos 4, `9` at pos 5): `53` approved (`42 + 8 + 2 + 1`), `43` returned `request_changes` (`14 + 14 + 7 + 8`), and `4` returned `comment` (`4 + 0 + 0 + 0`).
   - Like-for-like R3+ `follow_up` comparison (0 withdrawals, 0 carried-over findings in either cohort):
     - **With `BOUNDARY_AUDIT`** (`28` `follow_up` rounds across `13` PRs): `24` closed all prior blockers → **`21/24 (87.5%)` opened unlinked (`previous: null`) novel blockers**, only `3/24 (12.5%)` approved. Overall novel-blocker rate: `25/28 (89.3%)`. Among `29` summaries explicitly citing `"boundary audit"`, `28/29 (96.6%)` requested changes. Across all `35` R3+ audit rounds (`28 follow_up` + `7 full`), `23` of `53` novel blockers (`43.4%`) landed in a **different file** than the previous round's findings; triggers spanned all granularities (`10` lineage, `8` file, `7` hotspot, `9` pre-granularity-field oscillation, `1` bloat-only).
     - **Without `BOUNDARY_AUDIT`** (`16` `follow_up` rounds across `11` PRs): `12` entered with blockers, `6` closed all blockers → `2/6 (33.3%)` opened novel blockers, `4/6 (66.7%)` approved; overall novel-blocker rate `3/16 (18.8%)` (`5` repeat-only, `8` approved).
   - _Qualification:_ Recurrence selects harder PRs, and the unaudited closed-all cell is small (`n=6`), so removing the audit should be expected to lower R3+ failure rates toward Round 2's ~20–25% baseline rather than zero.
3. **88% of Astra split-review `security` passes silently refuse, while raw verdict validation catches 100% of them:**
   - Across all `75` Astra split reviews (`188` candidates: `124 kept`, `61 duplicate`, `3 rejected`), `security` refused **`66/75 (88.0%)`** (`"I can’t perform the requested vulnerability-discovery review..."`) and yielded **0 unique kept findings** (`1` duplicate, `8` clean).
   - **Exact schema-level refusal signature across all 75 splits:** **66/66 refusals** returned raw `verdict: "comment"` with `findings: []` and `resolutions: []`; **77/77 legitimate clean passes** (`37 compatibility + 32 correctness + 8 security`) returned raw `verdict: "approve"` (**100% recall, 0% false positives**).
   - Meanwhile, `0/189` single-pass Astra reviews refused and caught `47` security/isolation/auth/privacy findings holistically; `compatibility` had `59/74 (79.7%)` duplicates of `correctness` plus `13` unique compat-only kept findings (including wire-protocol and cross-language catches).
   - **Exact split input token breakdown (all 75 Astra splits; verifier ran on 45/75):**
     - `correctness`: 231k total (37.8%) / 45k uncached (29.8%)
     - `compatibility`: 255k total (41.7%) / 47k uncached (30.8%)
     - `security`: 38k total (**6.2%**) / 35k uncached (**23.3%**)
     - `verifier`: 88k total (14.4%) / 24k uncached (16.1%)
     - Dropping the refusing `security` pass saves **1 backend invocation per split**, **6.2% of total input tokens**, and **23.3% of uncached input tokens** (and avoids ~30% higher total spend than a hypothetical working 3-concern split).
4. **Oscillation & `new_loop` churn:**
   - `19` `stop_cause: oscillation` events across `10` PRs; `4/10` merged on the exact same head without fixing final findings (`2` admin-merged: `foreman#2264` and 1 private-repo PR; `2` cleared via `pair discuss` on private-repo PRs). `pair discuss` conceded `11/18 (61.1%)` times.
   - All `12` split `new_loop` jobs ran on a new head after fixing the prior loop's findings and opened 1–5 brand-new findings (`12/12` requested changes), vs. `1/1` single `new_loop` approving.

---

## 4. Decisions

### Settled / Converged Recommendations

- **Decision 1 — Non-blocking `low` advisories (Settled):** Adopt in-place using the existing `findings[]` array (no new `advisories[]` field, no DB migration, no `panel_authority.rs` change).
- **Decision 2 — R3+ Guardrails (Converged: Option 2A Phase 1 — delete `BOUNDARY_AUDIT` first; Reject 2B):**
  - Delete `BOUNDARY_AUDIT` whole-diff reopening on `follow_up` while preserving whole-diff fallback on `ChangedRange::NotShown` and `SameHead` resolution.
  - Reject immediate structural R3+ `medium` demotion (**2B**): it demotes by round number rather than cause, risks approving real fix-diff `medium` regressions, breaks severity floors / `category: divergence`, and invites severity inflation.
  - Replace the noisy 15% rate gate with **rolling-window outcome counts** (PRs reaching `5+` rounds and non-divergence hand-backs; 3.24-day baseline: `11` PRs and `12` non-divergence hand-back PRs). If spirals persist after PR 1–3, **Option 2C at file level only** (or location diagnostic) is the named fallback.
- **Decision 3 — Split Mode, Refusal Detection, Gating & `new_loop` (Converged: Option 3B + Common Refusal Detection + G1 now + `new_loop` single under `auto`, no ledger):**
  - **3B:** Collapse split from 3 concerns to **2 concerns** (`correctness` carrying the rubric's existing security/credential/isolation obligations + `compatibility` + upgraded 2-part `verifier`).
  - **Refusal detection at the common raw review boundary:** Validate raw model answers for BOTH single and split passes before settlement/synthesis so a refusal (`findings.is_empty() && resolutions.is_empty() && verdict != Approve`) can never silently approve a single review or pass a split concern.
  - **G1 now (defer G2):** Keep current `auto_split_risk_floors` gating unchanged during PR 3 because sub-150L yield (`n=10`, 0 high, 0 compat-only) was measured while `security` was dead 88% of the time. Re-evaluate `G2` (`changed_lines >= 150` on the risk-floor branch only) after PR 3 runs with working security coverage; `G3` is already available anytime as a zero-code config flip (`auto_split_risk_floors: false`).
  - **`new_loop`:** Run `ReviewScope::NewLoop` in `single` mode **under `ReviewMode::Auto` only** (1-line condition at `review_track.rs:255`, preserving `ReviewMode::Split` mandatory-split panel authority). Defer/drop the cross-loop ledger.

---

## 5. Proposals (Ordered Stacked PRs)

_(Note: Every PR modifies `crates/foreman-reviewerd/src/`, which triggers a split first review under today's daemon, and `review-rubric.md` is embedded at compile time — rebuild/restart `foreman-reviewerd` between merges to observe each step cleanly.)_

### PR 1 (Recommended Step 1) — Non-Blocking `low` Advisories

- **What changes:**
  - `crates/foreman-reviewerd/src/history.rs`:
    - In `settle_review`: return `ReviewVerdict::Approve` whenever no finding has `severity.requests_changes()` (keep `ReviewVerdict::Comment` and `TrackHeadStatus::CommentOnly` intact for historical records, schema, and secondary GitHub review events; do **not** modify `panel_authority.rs`).
    - In `open_findings`: exclude `low` findings from the open set (including in mixed rounds) so follow-up prompts do not ask for outcomes on advisories.
  - `crates/foreman-reviewerd/src/decision.rs` & `crates/foreman-reviewerd/src/store/admission.rs`:
    - In `after_discussion`: filter open findings by `severity.requests_changes()` only (so closing the last blocker approves even when a `low` advisory exists).
    - In `admit_discuss_job`: reject discussing a non-blocking `low` advisory as already non-open (keep `pair respond` available for optional historical notes).
  - `crates/foreman-reviewerd/src/service/publication.rs` & `crates/foreman-reviewerd/src/service/github_ops.rs`:
    - Partition `low` findings during rendering into a bounded **Advisories (non-blocking)** section, keeping blocking finding placement and the last-line loop metadata marker intact, and keeping `findings[]` IDs/indices and `verification[].merged_into` unchanged.
  - `packages/pair/skills/review-rubric.md`, `packages/pair/skills/implement/references/review-loop.md`, `packages/pair/hosts/claude/README.md`, and `packages/pair/PROVENANCE.md`:
    - Remove _"the author answers them before the PR is approved"_ (rubric line 9) and update verdict rules (line 35) so `low`-only approves with non-blocking advisories.
    - Document in `review-loop.md` that advisories are optional, autonomous lanes park on approval without addressing them, and an interactive author who chooses to push an advisory fix must check `loop.rounds_left > 0` first (it spends a normal round) and explicitly queue `pair review` on the new head (`follow-up` if base/merge-base unchanged, else `full`).
- **Expected effect:** Eliminates 100% of pure `low`-only extra rounds (~8% of Astra reviews) and stops `low` findings in `32` mixed rounds from opening advisory churn.
- **Prerequisites / safety gates:** Never retroactively approve historical `CommentOnly` panel rows; preserve `category: divergence` promotion to `>= medium`, re-raised severity floor (`finding.severity.max(open.severity)`), and secondary reviewer `COMMENT` GitHub event.
- **Done when:** Integration/unit tests verify: `low`-only approves (`verdict = approve`, check = `success`, `loop.next = stop`, `merge-plan` approves), mixed round with last blocker closed via `discuss` approves with `low` present, `admit_discuss_job` refuses `low`, re-raised blocker labeled `low` keeps earlier severity, `low` divergence still promotes to `medium` and blocks, secondary reviewer still posts GitHub `COMMENT` while storing `Approve`, historical `CommentOnly` records stay `FailedClosed`, and CI-fix/rebase accounting + split `merged_into` indices stay intact.

### PR 2 — Remove Automatic Whole-Diff `BOUNDARY_AUDIT` Reopening on `follow_up`

- **What changes:**
  - Delete `BoundaryAuditContext`, `prior_oscillation_heads`, and `push_boundary_audit` from `crates/foreman-reviewerd/src/history.rs`, `crates/foreman-reviewerd/src/prompt.rs`, and `crates/foreman-reviewerd/src/service/review_track.rs`. Keep `trace_recurrence`, `oscillation_warning`, `diff_growth`, and `stop_cause` (`Oscillation` / `Bloat`) hand-backs intact.
  - Keep `later_round_question` branching explicitly on `(scope, range)`:
    - `FollowUp` + `ChangedRange::Since`: inspect changes since the last round as fresh code (including direct regressions and affected callers across files), and do not reopen unrelated already-accepted code.
    - `FollowUp` + `ChangedRange::SameHead`: settle outstanding findings only.
    - `FollowUp` + `ChangedRange::NotShown` or continued `Full`: preserve whole-diff review fallback.
  - Delete _"or the prompt requests a boundary audit"_ from `packages/pair/skills/review-rubric.md:42` (no other rubric/severity prose changes in this PR so the removal's effect is isolated).
- **Expected effect:** Stops the daemon from commanding full-PR re-audits on R3+, moving R3+ `follow_up` failure rates from ~88% down toward Round 2's ~20–25% baseline and sharply cutting `5+`-round PRs and oscillation hand-backs.
- **Prerequisites / safety gates:** Preserve whole-diff fallback when incremental comparison is unavailable (`NotShown`) and cross-file interaction coverage for callers broken by the fix diff.
- **Done when:** Prompt/unit tests verify `FollowUp` with `Since` always includes `"do not reopen other code"` even after 2+ heads of recurrence or diff growth, `SameHead` settles open items, `NotShown` and `Full` keep whole-diff inspection, and `oscillation_warning` / `stop_cause: oscillation` / `stop_cause: bloat` hand-backs still fire unchanged.

### PR 3 — Split Mode 3B (2 Concerns), Common Refusal Detection, Upgraded Verifier Gate & `new_loop` Single under `auto`

- **What changes:**
  - **2-concern split (Option 3B):** Update `Concern::ALL` in `crates/foreman-reviewerd/src/split.rs` from `[Correctness, Security, Compatibility]` to `[Correctness, Compatibility]`, where `Correctness.focus()` explicitly covers _"concrete correctness, error-handling, and security/credential/isolation invariant failures in the changed behavior"_ (matching the holistic rubric that had 0/189 refusals), and `Compatibility.focus()` covers _"concrete cross-file, wire-protocol, host, and caller compatibility failures"_. Update `run_concerns` (`crates/foreman-reviewerd/src/service/review_panel.rs:612`), `"one of three concerns"` / `"Three reviewers"` prompt strings (`crates/foreman-reviewerd/src/prompt.rs:715-760`), fixtures, and `packages/pair/hosts/claude/README.md`. Preserve readability of historical `security.*` candidate IDs in stored payloads.
  - **Common raw-answer refusal detection:** Validate raw `ReviewerAnswer::Review` **before** settlement and split synthesis (covering BOTH single reviews and every split concern pass): if `findings.is_empty() && resolutions.is_empty() && verdict != ReviewVerdict::Approve`, fail the job with a dedicated bounded error code (`incomplete_review` / `reviewer_refusal`) instead of silently approving or treating as 0 findings. Fix `split()`'s synthesized wrapper at `crates/foreman-reviewerd/src/service/review_panel.rs:492` to emit `ReviewVerdict::Approve` when `findings.is_empty()` and `ReviewVerdict::RequestChanges` / `Approve` consistent with its findings (never fabricating `Comment` on an empty verified pass).
  - **Upgraded 2-part verifier gate (`crates/foreman-reviewerd/src/prompt.rs:748`):** Require every `kept` `medium` candidate's `verification[].reason` to establish: (1) **producer-side reachability** (the actual producer/caller/external code path that emits the state in production; reject impossible producer states and 3-way synthetic fault chains) and (2) **consequence & persistence** (invariant-breaking, data/privacy loss, stuck state, wrong automated action, or irreversible one-shot harm; downgrade 1-poll self-healing transients and rare completeness gaps in fail-closed heuristics to `low` advisory or `rejected`).
  - **`new_loop` under `auto`:** In `crates/foreman-reviewerd/src/service/review_track.rs:255`, select `Single` mode for `ReviewScope::NewLoop` when `config.review_mode == ReviewMode::Auto` (preserving `Split` under mandatory `ReviewMode::Split` so panel authority in `store/panel.rs:153` stays valid). Keep `G1` (`auto_split_risk_floors` unchanged) during this rollout.
- **Expected effect:** Restores real security coverage on split reviews (from 12% to ~100%), removes 1 backend invocation per split (-6.2% total / -23.3% uncached input tokens), eliminates silent refusal approvals on both single and split paths, and stops founder `new_loop` resets under `auto` from re-splitting.
- **Prerequisites / safety gates:** Must land concern merge and refusal detection in the **same PR** (shipping refusal detection before removing the standalone `security` concern would fail ~88% of live Astra splits). Note: forced `ReviewMode::Split` deployments see a `policy_rev` change; `ReviewMode::Auto` deployments retain existing approvals unchanged.
- **Done when:** Tests verify: 2-concern split runs `correctness` + `compatibility` + `verifier`; empty `comment` with no resolutions fails on BOTH single and split concern paths with the dedicated error code; legitimate empty `approve` succeeds on both single and split paths; `NewLoop` selects `Single` under `Auto` and `Split` under `ReviewMode::Split`; verifier prompt includes the 2-part gate.

### PR 4 — Rubric Proportionality & Fail-Closed Heuristic Calibration

- **What changes:**
  - Tighten `packages/pair/skills/review-rubric.md` (`medium` definition and defect bar) to distinguish fail-open / invariant-breaking / irreversible defects from fail-closed best-effort heuristics and 1-poll self-healing transients, and require concrete producer/caller reachability for blocking `medium` findings.
  - Ship separately after PR 2 so the rubric change's effect can be measured cleanly against PR 2's post-audit baseline.
- **Expected effect:** Reduces speculative P2 churn on R1 and R2 without moving mechanical merge rules into prompts.
- **Done when:** `packages/pair/PROVENANCE.md` and rubric-schema tests pass; post-launch window tracks verifier rejection rate, `pair discuss` concession rate, and `5+`-round PR counts.

---

## 6. Not Verified / Post-Launch Measurements

- **Live security refusal rate under 3B (`correctness` with rubric security obligations):** Single-pass holistic reviews refused `0/189` times, but the 2-concern split prompt has not yet been executed live against `gpt-6.3-astra`. Measure `incomplete_review` error rate on the first 20–30 live splits after PR 3.
- **Post-PR-2/PR-3 rolling-window outcome gate:** After 1–2 coordinator weeks (~150–250 reviews), measure from `pair --json result` + `foreman telemetry export`:
  1. PRs reaching `5+` rounds (baseline: `11` in 3.24 days) and non-divergence hand-back PRs (baseline: `12`).
  2. Verifier rejection rate (baseline: `3/188 = 1.6%`) and `pair discuss` concession rate (baseline: `11/18 = 61.1%`).
  3. Sub-150-line risk-floor split yield under a _working_ 2-concern split — use this to decide whether to enable **G2** (`changed_lines >= 150` on risk-floor branch) later.
  4. Only if `5+`-round PRs remain unacceptable after PR 1–4, consider **Option 2C at file level only** as the fallback.

---

## Appendix: Verification Log

- **Run directory:** retained locally outside the repository (`2026-12-30-pair-review-hill-climb`)
- **Artifacts:** `draft.md`, `ver-a-brief.md`, `ver-a-r1.md` (`claude-fable-5-2`, effort `high`), `ver-b-brief.md`, `ver-b-r1.md` (`gpt-6.3-astra`, effort `high`), `run.json`.

### Material Corrections Adopted from Independent Verification

| Source                                    | Correction                                                                                                                                                                                                                                | Plan Update                                                                                                                                                                                                               |
| ----------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Verifier A (F2) + Verifier B (F3)         | Refusal detection at `SplitResponses::aggregate` alone leaves single-pass approvals vulnerable to silent refusal (`verdict: comment, findings: []`), and `split()` itself constructs `Comment` on empty findings (`review_panel.rs:492`). | Moved refusal detection to the common raw-answer boundary (single + split); fixed `split()` wrapper verdict; verified `66/66` recall and `0/77` false positives offline.                                                  |
| Verifier B (F4) + Verifier A (F10)        | Changing `settle_review` alone leaves `low` findings open in `32` mixed rounds via `open_findings` and `admit_discuss_job`; conversely `panel_authority.rs` and a new `advisories[]` field are unnecessary/harmful.                       | Filtered `open_findings`, `after_discussion`, and `admit_discuss_job` by `severity.requests_changes()`; kept `findings[]` and `panel_authority.rs` untouched; rendered `Advisories` cleanly during publication.           |
| Verifier A (F1, F3) + Verifier B (F1)     | Original `91.4%` vs `18.8%` mixed denominators and was confounded by selection bias; the `>15%` Phase 2 rate gate was already exceeded by the no-audit baseline and unreadable at small `n`.                                              | Recomputed exact like-for-like R3+ cross-tab (`21/24 = 87.5%` vs `2/6 = 33.3%`, reconciled `42+8+2+1=53` approvals); replaced `>15%` gate with rolling-window outcome counts (`5+`-round PRs, non-divergence hand-backs). |
| Verifier A (F4) + Verifier B (F5)         | Removing the cheap refusing `security` pass saves ~6.2% of total input tokens (23.3% uncached), not 25–30% total.                                                                                                                         | Corrected token numbers across all 75 splits (`38k/612k = 6.2%` total, `35k/151k = 23.3%` uncached; 1 fewer invocation per split).                                                                                        |
| Verifier A (F5, F8) + Verifier B (F6)     | Sub-150L split evidence was gathered with `security` dead; `new_loop` cross-loop ledger is over-engineered and forcing `single` under `ReviewMode::Split` would break panel authority.                                                    | Kept **G1** during PR 3; dropped cross-loop ledger; scoped `new_loop` `single` override to `ReviewMode::Auto` only.                                                                                                       |
| Verifier B (F2) + Verifier A (F6, F7, F9) | Follow-up needs explicit `ChangedRange::NotShown` / `SameHead` fallback; post-approval advisory fix spends a normal round; PR 1 bundled too many changes and referenced non-blocking `low` before Decision 1 landed.                      | Reordered PRs (Decision 1 → Audit deletion → Split 3B + Refusal + `new_loop` → Rubric prose); dropped separate PR 5; documented `NotShown`/`SameHead` and post-approval `rounds_left` guard.                              |

### Complexity Trade-offs Held / Deferred

- **Held out Option 2B (structural R3+ `medium` demotion) and Option 2C (file-level filter):** Deferred until PR 1–4 run live, avoiding Goodhart severity inflation and accidental suppression of genuine fix-diff regressions.
- **Held out G2 (`<150L` risk-floor cutoff) until post-PR-3 measurement:** Avoids prematurely narrowing risk-floor coverage using data collected while `security` was dead.
- **Dropped PR 5 (9-field telemetry expansion) and `new_loop` cross-loop ledger:** Existing `pair --json result` already exposes those fields for offline analysis, and only `incomplete_review` failure classification needs native recording (folded into PR 3).
