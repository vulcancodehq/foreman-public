# Changelog

## 0.346.1 — 2027-01-02

### docs(rfcs): add RFC for Tier 3 E2E self-healing and dual-view catalog cache

#### What changed

Added the settled RFC `docs/rfcs/2027-01-02-tier3-e2e-autofix-and-catalog-cache.md` and indexed it under `## RFCs` in `docs/README.md`.

#### Why

Records the verified dual-view `RepoCatalogCache` fix for periodic `invalid goal: unknown native issue type Bug` warnings and the settled Tier 3 autonomous E2E self-healing rollout plan before filing downstream implementation issues.

#### Decisions

- Selected automated split-job macOS Tier 3 PR proofs (credential-free Git bundle, digest verification, staged suite rollout, release-token exclusion) for the external verification rollout.
- Deferred a host-local `budgets.max_open_prs` cap in `foreman-coordinatord` for initial Tier 3 rollout in favor of existing repo `max_parallel` / `touches`-overlap bounds and optional single-episode external throttling.

### docs(unattended): cover Tier 3 suites in E2E cycle guidance

#### What changed

The E2E cycle guidance tells judges on Linux to reproduce failures with Rust or Node tests that run there, to send defects that only macOS shows to the founder, and to limit a fix to the root cause of the assigned case. It no longer names private repositories. The unattended guide explains how Linux smoke and Tier 3 proofs share one check entry and its pending timeout, and how a replacement proof ends a timeout hold.

#### Why

Unattended Linux hosts are about to handle Tier 3 failures, whose harness runs only on disposable macOS runners.

### fix(foremand): keep the repository catalog for planning during a refresh

#### What changed

- While `foremand` refreshes a repository's catalog, `bootstrap`, `plan`, `reconcile` and `refine.next` keep using the last published catalog. Goals that select by `type` or `priority` no longer fail during each catch-up sync.
- Automatic arming and `rearm` still refuse with `repo-catalog-unavailable` while a refresh is in flight, and after one that failed or was incomplete.

#### Why

Each refresh cleared the cached catalog before it asked GitHub for a new one. Until the answer arrived, planning knew no issue types or labels.

#### Decisions

- One read under one lock returns the catalog and whether it is fresh, so an old catalog is never paired with a newer refresh's freshness.
- A confirmed refresh failure still clears the catalog for planning too, so the failure stays visible.

### docs(rfcs): add RFC for scheduled observation checks v1.1

#### What changed

Added the verified RFC `docs/rfcs/2027-01-02-scheduled-checks-v1-1.md` and indexed it under `## RFCs` in `docs/README.md`.

#### Why

Records the settled Scheduled Observation Checks v1.1 specification before filing the downstream implementation Epic and leaves, covering deterministic human-readable Markdown rendering, backwards-compatible string-token and sample provenance extensions, opt-in per-issue observation lifecycle with clean cutover, and optional open-weights informational edge summaries.

#### Decisions

- Adopted per-issue observation storage (`observations:` in `.github/foreman.yml`, mutually exclusive with `observations_issue`) with two non-reserved labels (`observation` and `observation-failed`) and clean manual cutover instead of a migration CLI or dual-source drain.
- Kept optional `checks.summary_judge` built on Foreman's `/etc/foreman/providers.json` + `ClaudeProviderRoute` + `foremand lane-exec` stack with `ReadonlyTools::None` and an isolated daily summary counter separate from `max_daily_wakes`.

## 0.346.0 — 2027-01-01

### fix(contract): exclude RFC citations from draft path overlap

#### What changed

A backticked token that is entirely one canonical `docs/rfcs/**/*.md` citation no longer counts as a draft path. This covers an optional leading `./` and a trailing `?query`, `#fragment` or `:<lines>` suffix, including comma-separated lines and ranges. Drafts that share only an RFC citation no longer trigger `sibling-leaves-unlinked` or get reordered by refinement selection, and a synthetic seed leaf that cites an RFC is no longer taken for a UI leaf under a broad `docs/**` glob.

#### Why

Leaves of one Epic usually cite the same RFC, which merged lanes do not edit. Treating the citation as a shared path forced needless body repairs while filing.

#### Decisions

- Composite tokens, non-numeric `:suffix` tokens and suffixes containing `/`, `;`, `,` or `|` still count as draft paths.
- Declared `lane.touches` on an RFC path still overlap between two refined leaves.
- The contract version stays at 2 because the rule is a warning.

### feat(investigate): default founder investigations to RFC mode

#### What changed

- `/foreman-investigate <topic>` and `/foreman investigate <topic>` draft an RFC without asking which mode to use. `--rfc` still works as an alias.
- `--qa`, `--issue`, `--question` and `--commit` select read-only Q&A. `/foreman` adds `--qa` to factual how/why questions, unless you wrote a mode flag yourself.
- Conflicting, repeated or unknown leading options are refused before drafting, and so is RFC mode for the coordinator.
- `foreman routes` reports the new default and `--qa` for `investigate`.

#### Why

Plan and design requests stopped on a question about `--rfc` before any work started. Coordinator questions always carry `--issue`, `--question` and `--commit`, so they stay read-only.

#### Decisions

- The standing rule in `AGENTS.md` that only the founder merges RFC PRs covers both the default and `--rfc`.

### feat(investigate): carry approved RFC scope through check-in and filing

#### What changed

RFCs include a Filing table with the metadata and native dependencies of every issue they would create. Verifiers report public-mirror hygiene and option coverage in every round. The Founder Handoff offers three scopes: choices only, RFC PR only, or the full bundle.

The RFC check-in settles the selected options in one place, runs the repository's own formatter, and compares the committed text before every push. It opens `foreman-issue` or `foreman-file` itself on every host, and those skills accept the approved closing issue, single issue or Epic without asking again. `foreman routes` discloses these writes.

#### Why

After approving an RFC, the founder still had to authorize the closing issue, approve formatter-only changes and start filing by hand. Conditional decision text could also reach the committed RFC.

#### Decisions

Agreement that names no scope means choices only. The founder still merges the RFC PR, and filing resumes after the merged text is verified. Payload previews, dry runs and safety stops are unchanged.

### feat(investigate): land approved full-bundle RFC PRs through Pair review

#### What changed

An approved full bundle for a `Verified (findings and proposals)` RFC now runs Pair review, arms auto-merge for exactly the reviewed commit, watches the merge, verifies the merged text, removes its worktree and branch, and continues to filing. The Founder Handoff lists these steps before the founder consents, and `foreman routes` discloses them.

The skill's static checks validate `pair` commands and allow only head-locked `gh pr merge`, `gh pr merge --disable-auto` and `gh pr edit --body-file`, in the RFC handoff reference alone.

#### Why

The founder had to review, merge and clean up each verified documentation PR by hand before the filed work could be refined without missing-RFC warnings.

#### Decisions

Landing needs positive evidence of repository, Pair and host policy and of enforced protections. Without it, the PR stays open for the founder. Repairs never touch the RFC and are limited to one follow-up review. RFC PR only, unverified exceptions and same-family verification keep the founder merge.

### feat(investigate): add opt-in auto mode and end-to-end delegation routing

#### What changed

`foreman-investigate` accepts `--auto` in RFC mode. It approves the full bundle in advance: the session settles its recommendations before the final verification round, then opens, lands and files the RFC without another prompt. `/foreman` adds `--auto` only when the founder's message delegates the decisions, the merge and the filing together. `foreman routes` and the docs disclose the mode and its gates.

#### Why

A founder who wants well-verified recommendations to land and file on their own still had to answer the handoff on every run.

#### Decisions

Five gates over the final verifier reports must pass before any write outside the run directory. Afterwards only the status line, one log line and formatter output may change the RFC. The repository's deterministic hygiene check must pass before the push and before auto-merge is armed. A failed gate falls back to the usual handoff, and a repository without that check leaves the merge to the founder.

### docs(agents): align the RFC merge exception with auto mode

#### What changed

The standing RFC PR merge exception in `AGENTS.md` now also covers opt-in `--auto` runs of `foreman-investigate`. They may land a `Verified (findings and proposals)` RFC when all five entry gates and the worktree hygiene landing gate pass and the committed RFC still matches the digest that passed. A missing deterministic RFC hygiene check joins the cases that keep the founder merge.

#### Why

The `--auto` handoff follows the standing rules in `AGENTS.md`, which allowed automated landing only for a founder-approved displayed full bundle. Auto runs on this repository therefore met contradictory instructions.

## 0.345.0 — 2027-01-01

### docs(rfcs): add RFC for post-divergence continuation, refinement parity, and admission SLO visibility

#### What changed

Added the independently verified canonical RFC `docs/rfcs/2027-01-01-post-divergence-refinement-and-slo-gaps.md` and indexed it under `## RFCs` in `docs/README.md`.

#### Why

Checking in the verified RFC gives upcoming implementation work a durable canonical specification on the default branch for `foreman lint` and `foreman refine` RFC grounding.

#### Decisions

- Adopt Option A across all three RFC decisions: align post-divergence review continuation with ordinary follow-ups plus base-ref fallback (PR 1), enforce `Callers:` parity on `architecture` drafts without a single-citation RFC gate (PR 2), and split `foreman activity --slo` into two exact observed buckets while keeping `.github/foreman.yml` at `refine_ahead: 0` (PR 3).
- Defer `declaration_paths` disjoint open-PR lookahead, per-section RFC disposition gating, and cold-vs-inter-wave SLO attribution based on cross-model verification findings.
- Leave this documentation-only RFC PR open and unarmed for founder review and merge.

### feat(reviewerd): continue with a follow-up review after a divergence ruling

#### What changed

- After a coordinator rules on a divergence, Pair continues the loop with a follow-up review when the base branch and merge base are unchanged, and with a full review otherwise.
- `foreman-reviewerd` reviews the whole diff when the base branch of a PR changed since the last round, even if the head and merge base did not.
- Follow-up prompts tell the reviewer to judge open findings against the current Decisions of the linked issues, and to keep a deferred scope divergence open when its amendment authority cannot be verified.

#### Why

Resumed divergence lanes spent a whole-diff review on unchanged code, while a retargeted PR could get an incremental one.

#### Decisions

- Accepted code is not audited again after a ruling on an unchanged base (RFC `2027-01-01-post-divergence-refinement-and-slo-gaps`, Decision 1A).
- The daemon does not reject a resolution that lacks authority. An unanswered divergence still carries over at `medium` or higher and hands back.

### feat(refine): require cited callers on architecture drafts

#### What changed

An `architecture` refinement draft needs a `Callers:` bullet that cites `path#symbol` or says `none (<reason>)`, as `feature`, `bug` and `refactor` drafts do. `validate-draft`, `patch-draft` and apply refuse a missing, blank or bare `none` bullet as `callers-required`. `routine` drafts stay exempt.

#### Why

Architecture drafts have the widest effect, but any non-empty `Callers:` text passed.

#### Decisions

- `callers-required` replaces the weaker `architecture-callers` rule, so one rule covers validation, apply and the coordinator's mechanical retry.
- The coordinator reads `architecture-callers` from a `foremand` that is not upgraded yet as `callers-required`, so the mechanical retry still works during an upgrade.

### feat(activity): split zero-active eligible time into two buckets

#### What changed

`foreman activity --slo` reports `ready_unlaunched_minutes` and `awaiting_refinement_minutes`, which add up to `zero_active_eligible_minutes`. Human output shows them on one line. Both are absent unless the admission log was read. Existing values do not change.

#### Why

One idle total could not tell a slow launch of ready work from a wait for refinement.

#### Decisions

- Time is ready while any session of the repository has an unlaunched admitted issue, so that bucket wins when overlapping sessions disagree.
- The split uses the existing admission records, so older logs work.

### docs(rfcs): add RFC for streamlining foreman-investigate end-to-end flow

#### What changed

Added the independently verified canonical RFC `docs/rfcs/2027-01-01-investigate-e2e-flow.md` and indexed it under `## RFCs` in `docs/README.md`.

#### Why

Provide the committed canonical specification on `main` for the five-PR plan covering `declaration_paths` RFC exclusion, RFC-by-default routing in `foreman-investigate`, Filing table and host-portable handoff, head-bound standalone Pair landing and cleanup, and opt-in `--auto` mode.

## 0.344.0 — 2027-01-01

### feat(pane-bridge): emit OSC 2 terminal titles for hc coordinator panes

#### What changed

- `foreman-pane-bridge` now emits an OSC 2 terminal title (`ESC ] 2 ; <title> ESC \`) alongside OSC 7501 status updates for `hc` coordinator panes only, neutralized and capped to `MAX_TITLE_BYTES` (80 bytes), leaving non-coordinator lane, review, and QA panes unchanged.
- Coordinator pane views now format their title as `<repo> (<owner>)` (or a bounded prefix with a deterministic 8-hex repository hash when longer than 80 bytes), keeping distinct repositories with identical repo names or shared long prefixes distinguishable in the sidebar.
- Updated `docs/unattended.md` to document OSC 2 terminal titles for `hc` coordinator panes sharing a Herdr Desktop space.

#### Why

When multiple autonomous coordinators share one Herdr Desktop `hc` space, unnamed top-level tabs with empty terminal titles fall back to tab indices (`1`, `2`) in the **Agents** sidebar. Setting a repository-qualified OSC 2 terminal title on coordinator panes lets Herdr Desktop display each coordinator distinctly by repository at a glance.

#### Decisions

- Gate OSC 2 emission on `id.is_coordinator()` inside `follower::Screen` so explicit `--hc-space` top-level lane, review, and QA tabs keep their existing naming untouched.
- Include both repository name and owner (`<name> (<owner>)`) with a full-repository hash fallback past 80 bytes so distinct repositories never collapse onto the same sidebar label.

## 0.343.0 — 2027-01-01

### feat(contract): add observations issue config and check schemas

#### What changed

`.github/foreman.yml` accepts an optional `observations_issue`, a positive integer other than `control_issue`. The open issue it names is exempt from backlog work when its body has the line `<!-- foreman: observations issue -->`. If the issue is missing, closed or unmarked, lint reports the warning `observations-issue-missing`. The offline `publish-backlog` snapshot accepts the key too.

The contract adds the `foreman-check:v1` and `foreman-check-result:v1` schemas with Rust validators. A schedule carries typed GitHub or telemetry probe inputs, readiness conditions and assertions. The contract also defines the filing authority of a founder-signed check.

#### Why

Scheduled observation checks need a permanent ledger that is not the repository's pause switch. An optional key keeps existing Contract v2 repositories valid.

#### Decisions

- Upgrade every Foreman host before committing `observations_issue`: older releases refuse unknown configuration keys.
- Check results accept only numbers and booleans as metrics, so they cannot carry prose.

### feat(check): add signed checks, the foreman check CLI and check RPCs

#### What changed

`foreman check` creates the founder's Ed25519 key, validates check drafts offline, and signs schedules and cancellations. `--publish` posts them to the repository's `observations_issue` through `foremand`. `foreman check list` and `show` report one state per check, plus every check comment that was ignored.

`foremand` serves `check.list`, `check.show`, `check.publish` and `check.record_outcome` on the founder socket. It verifies each record against the new `check_founder_public_key` setting in `foremand.yml`. Each comment is posted at most once, and its delivery is reported as `delivered`, `failed`, `uncertain` or `skipped`.

#### Why

Foreman publishes checks as its GitHub App, and comments can be edited, so neither the author nor the text proves that the founder approved a check. A signature over the whole record does.

#### Decisions

- `check.publish` and `check.record_outcome` read the ledger before writing. They refuse a reused `check_id`, a check that is no longer pending, and a target-only retry whose anchor comment is not the accepted result.
- A delivery reports GitHub's status as `http_status`, because `status` names the outcome.
- Checks stay off until `check_founder_public_key` is set.

### feat(coordinator): add the scheduled observation check loop

#### What changed

`foreman-coordinatord` runs the checks that the founder signs with `foreman check schedule`. It polls the repository's `observations_issue`, evaluates each check in its window against GitHub or one telemetry endpoint, and posts one result through `foremand`. A new `checks` block in `coordinatord.yml` turns it on.

Alerts have new `check_*` statuses, and `inspect` and `health.json` have a `checks` section.

#### Why

Some changes can only be judged days after they merge. Until now the founder had to remember to look.

#### Decisions

- Assertions decide. A judge sees only checks that passed and can only confirm or downgrade them. Its wakes have their own daily cap and also count in `max_daily_wakes`.
- If the observations issue cannot be read in full, every check is suspended with one alert.
- The result is always posted before the summary on the target issue. A result whose answer was lost is posted again only after a full read shows that it is missing. Such a summary is never repeated.
- A failed check only raises an alert. `allow_issue_filing` accepts only `false`.

### feat(routes): add the schedule route and foreman-schedule skill

#### What changed

`foreman routes` lists a `schedule` route that opens the new packaged `foreman-schedule` skill on Claude Code, Codex and Antigravity. The skill turns follow-up notes into observation check drafts, validates and signs them offline, and publishes them after the founder approves one summary. The setup guide covers pinning and holding the observations issue, the signing key and the upgrade that must come before `observations_issue` is committed.

#### Why

Founders had to write check drafts by hand and run several commands to schedule an observation after a merge.

#### Decisions

- The `verify` route keeps its recipe audit workflow, so scheduling has its own route.
- The skill runs `foreman check list` before asking for approval, so a reused check ID, a missing public key or a different configured issue stops it early.

### feat(coordinator): file a Bug for a failed observation check

#### What changed

A failed scheduled check can file a Bug if its signed schedule says `on_fail: file_issue` and `coordinatord.yml` sets `checks.allow_issue_filing: true`. The new keys `filing_area`, `filing_priority` and `filing_milestone` supply what the check's `target_issue` does not.

`check.record_outcome` has the modes `file_failure` and `reconcile_failure`. `inspect`, `health.json` and the alerts show how a filing ended.

#### Why

The founder had to open an issue by hand for every failed check.

#### Decisions

- A telemetry failure is filed only after a second failed read on the next run. A telemetry failure that only a judge saw is not filed, because a read cannot confirm it.
- A Bug is requested again only after a proven refusal, at most three times. After a lost answer or a crash the daemon only searches open and closed issues, and tells the founder if it finds nothing.
- The result waits for the filing, so that it can name the filed or linked issue.
- A filed Bug is titled after its check and not with the goal's `case_title_prefix`, so that filing alone never admits it as work of the goal.

## 0.342.0 — 2026-12-31

### feat(pane-bridge): show harness and DeepSeek logos in hc panes

#### What changed

- `hc` panes of `foreman-pane-bridge` report `claude`, `codex`, `antigravity` or `deepseek` as their app, and `foreman` if none of these is known. Herdr Desktop shows the matching logo, and the logo changes in place when the agent changes.
- `docs/unattended.md` describes the logos and the Herdr Desktop entry for a DeepSeek icon.

#### Why

Every mirrored pane showed the same generic icon, whatever ran in it.

#### Decisions

- A DeepSeek model decides before the harness, and a known harness before a native route. Gemini models on `agy` keep the Antigravity logo.
- The app is a closed set, so a status frame stays within its 512 bytes. A state update without an app counts as `foreman`.
- The bridge does not write the Herdr Desktop configuration.

### feat(pane-bridge): name hc panes after their issue

#### What changed

- `hc` panes of `foreman-pane-bridge` are named `<repo4>-lane-<issue>`, `<repo4>-design-<issue>`, `<repo4>-review-<issue>-<round>`, `<repo4>-discuss-<issue>-<round>`, `<repo4>-qa-<issue>` and `<repo4>-coord`, without `fm-` and without a hash. Sidecar panes fall back to `pr<pr>` if no issue is known.
- A name that `hc` already has gets `-2` up to `-16`. After 16 taken names the terminal has no name.
- A lane that starts or resumes unseen gets its pane and log reader once its row is known, the lanes query fails or 2 seconds pass.

#### Why

The prefix and the hash hid the issue in the Herdr Desktop sidebar, and review panes named the pull request instead of the issue.

#### Decisions

- `hc` cannot rename a terminal, so the bridge waits up to 2 seconds to learn whether a new lane is a designer.
- A base name has at most 29 bytes, so that every suffix fits the 32 bytes of `hc`. Only the number is cut, never the round.

### feat(coordinator): skip re-confirmation for mechanical batch body edits

#### What changed

`/foreman-file` applies body edits to issues it created in the current batch under the batch's existing authority when they only link returned issue numbers, insert interaction items already shown, or make mechanical lint repairs that preserve scope and every `Done when` item. A dry run and an unchanged re-read still come first. Scope changes, unnamed relations, new leaves, unnamed RFC paths and external edits still require confirmation, and issues that predate the batch stay untouched.

Draft paths no longer include backticked tokens that start with `@`, so sibling leaves that name the same scoped package do not trigger `sibling-leaves-unlinked`.

#### Why

Filing an Epic asked the founder to confirm trivial edits to issues the same batch had just created, and lint treated scoped package names as shared repository paths.

#### Decisions

- `foreman issue-write --body-file` already refuses unauthorized `Done when` changes, so no new flag is needed.
- The exclusion lives in the shared draft-path definition, so `synthetic-seed-unordered` and refinement overlap hints follow it too. The contract stays at version 2 because the change only narrows a warning.

### feat(relayd): add workflow host policy, broker client, and pair push routing

#### What changed

- `relayd.json` accepts a `workflows` block, which is off by default. It lists the Tier 1, Tier 2 and denied workflow paths and the hosted runners of each repository. `relay.policy` reports the paths when the block is enabled.
- The relay's broker client can request the workflow push and merge tokens. Nothing calls it yet.
- `pair push` sends granted workflow files to the relay as a separate `relay.workflow_commit` request. If a push also has other changes, those are committed first and the workflow commit follows. `pair push` still refuses ungranted workflow files, workflow deletions and workflow files on `pr-pictures`.

#### Why

These are the parts that a lane needs before it can publish a workflow change that its issue names. The relay does not serve `relay.workflow_commit` yet, and no lane receives workflow grants, so behaviour does not change until later PRs add both.

#### Decisions

- A mixed push creates two commits. If the second one fails, the error names the first commit so that the lane can continue from the branch tip.
- Enabling `workflows` without an explicit repository and path is refused, as are wildcards and repeated entries.

### feat(relayd): add typed relay.workflow_commit RPC and isolation tests

#### What changed

- The relay serves `relay.workflow_commit`, which commits granted `.github/workflows/*` files to the lane's own issue branch. It checks the lane capability, the host policy, the grants and the branch, then compares each file with the live default branch.
- The relay requests the workflow push token only after every check passes, and removes it from every reply. It uses the ordinary lane token to read GitHub.
- A request that passes the file checks but names a branch that does not exist gets `branch_not_found`, so `pair push` can create the branch and retry.

#### Why

Lanes need one narrow way to publish a workflow change that their issue names. `relay.graphql` still refuses every workflow file. No lane receives workflow grants yet, so nothing can use the operation until a later PR adds them.

#### Decisions

- One query reads the branch tip, the default branch and the base files, so that all of them describe the same moment.
- Symlinked, truncated or non-text base files count as unreadable and are refused.
- Tier 2 files are accepted only when the relay is PR-only.

### feat(relayd): add workflow PR classifier and founder workflow landing RPCs

#### What changed

- The founder can call `relay.classify_workflow_pr` to learn whether a pull request, at one exact head commit, changes no workflow file, is eligible for automated landing, needs a founder, or could not be verified.
- The founder can call `relay.workflow_land` to merge an eligible pull request or arm auto-merge on it. The relay classifies the pull request again first, and uses the workflow merge token only for that one mutation.
- Lanes are refused both operations. A PR-only relay refuses every landing.

#### Why

A pull request that changes `.github/workflows/*` may land without a founder only when every change is proven safe. `foremand` needs one place that decides this and holds the token for it. Nothing calls these operations yet, and lane merge requests are not guarded until a later PR.

#### Decisions

- The relay reads the pull request again after it lists the files. If the head, the base or the file count moved, the verdict is `unknown`.
- Both names of a renamed file count as changed. A file list that does not match the pull request's file count is `unknown`.
- A workflow pull request whose base is not the default branch, or that changes more than 16 workflow files, needs a founder.
- A host without a workflow policy for the repository holds every workflow pull request.

### feat(relayd): add unconditional lane workflow landing guard and dispatch refusal tests

#### What changed

- The relay classifies every pull request that a lane merges with `gh pr merge` or arms with `enablePullRequestAutoMerge`, and pins the request to the classified head commit. A plain `--disable-auto` is unchanged.
- A pull request without workflow changes lands with the lane token. One that is eligible for automated landing uses the workflow merge token, in a request that does nothing else. Any other is refused.
- `gh pr merge` needs exactly one pull request number, URL or branch. `enablePullRequestAutoMerge` needs its input in a GraphQL variable.

#### Why

Hosts share one lanes App, so a host without a workflow policy could otherwise land a workflow change that another host holds.

#### Decisions

- The guard runs on every host. Without a workflow policy for the repository, every workflow pull request needs a founder.
- A branch selector is refused when a fork has an open pull request from a branch of the same name. Use the number instead.

### feat(foremand): persist per-file workflow grants across launch and resume

#### What changed

- At launch, `foremand` intersects the issue's `touches` with the `workflows` policy of `foreman-relayd` and stores the resulting per-file grants on the lane. The lane's capability carries them.
- Every mint checks the stored grants again against the current policy and sidecars. A resume never reads the issue body for grants, so an edited issue cannot add one.
- A grant is minted only when the broker, relay, reviewer and, with Visual QA enabled, `foreman-qad` accept workflow claims and the broker's `workflow_app` covers the repository. Otherwise the lane starts without workflow authority.
- The new `workflow_scope_decided` event reports the granted files, the refused files and the reasons. Lanes that touch no workflow file cause no extra sidecar requests and no event.

#### Why

A lane needs bounded authority to publish routine workflow edits, and that authority must not grow after launch. See [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

#### Decisions

- The stored grants are the ceiling for the whole attempt. A resume narrows only the minted capability, so a grant can return when the policy or a sidecar recovers.
- A stored Tier 2 grant becomes Tier 1 when the host allows the file only in Tier 1. A stored Tier 1 grant is dropped when the host allows only Tier 2.

### feat(foremand): guard PR landing with 4-state workflow classification

#### What changed

- Before `foremand` arms or merges a PR, previews `foreman rearm` or parks a lane after approval because its PR is already armed, `foreman-relayd` classifies the PR at its exact head.
- A PR without workflow changes lands as before. One with only Tier 1 workflow changes lands through `relay.workflow_land`, by squash only. If GitHub reports a clean status, `foremand` checks the required checks and its authority again, then asks the relay to merge.
- A PR that needs the founder is refused. An inconclusive answer, another head commit or an unreachable relay also lands nothing, and an arm owed after approval is tried again.
- Disarming never asks for a classification, and `disable_auto_merge` refuses before one.
- `foreman rearm` exits `1` for a definite refusal and keeps `2` for failures that decided nothing.

#### Why

A lane could arm a PR and then push a workflow file, and `foremand` would have confirmed or landed it without the relay's verdict. See [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

#### Decisions

- A host whose `foreman-relayd` is down can no longer arm or merge any PR through `foremand`, because it cannot rule out workflow changes.
- A founder hold settles the arm owed after approval. An inconclusive verdict keeps it owed, so that a failed GitHub read does not strand the PR.

### feat(doctor): add workflow publication readiness checks and update docs

#### What changed

- `foreman doctor` reports `workflow_publication` as `disabled`, `locally_ready` or `incompatible` for the repositories that the relay enables. A ready host also lists the `externally_unverified` GitHub settings that a founder must audit.
- The check fails on every host whose broker configures `workflows` for lane tokens.
- The setup, isolation and command guides cover the opt-in configuration, the relay operations and the audit.

#### Why

Workflow publication depends on settings in three daemons and on GitHub. A founder needs to see a local mismatch before a lane does, and which settings doctor cannot verify.

#### Decisions

- A relay that does not know `relay.policy` counts as `disabled`, because it predates workflow publication. Any other failure to read the policy fails the check.
- The check skips when the relay probe did not pass, because that probe already reports the cause.
- `allow_tier2` on a relay without `pr_only` fails, because the relay would refuse every Tier 2 change.

### feat(foremand): guard manual armed-PR parking with workflow classification

#### What changed

- `foreman park-armed` and `pair land --park-armed` park a lane for an open, armed PR only after `foreman-relayd` classifies the PR at its live head as free of workflow changes or as Tier 1 only.
- If the PR needs the founder, or the relay is unreachable, inconclusive or answers for another head commit, `foremand` refuses with `conflict`. The lane keeps running with its capability.
- A merged PR still settles its lane without asking the relay.

#### Why

Requested parking was the last path that accepted an armed PR without the relay's verdict. See [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

## 0.341.0 — 2026-12-31

### feat(reviewerd): make low review findings non-blocking advisories

#### What changed

A Pair review without `medium` or more severe findings approves the pull request. `low` findings stay in `findings[]`, and the posted review lists them under `Advisories (non-blocking)` instead of inline. They are never open, so closing the last blocking finding approves the pull request, and `pair discuss` refuses them. `pair respond` still accepts a note on one.

#### Why

Reviews with only `low` findings withheld the approval, which cost extra pushes, review rounds and discussions over minor notes.

#### Decisions

- `low` findings keep their place, IDs and order in the stored payload, so no schema or migration changes. Stored `comment` verdicts still approve nothing.
- The advisory section is limited to about 8,000 bytes.

### feat(reviewerd): keep follow-up reviews incremental

#### What changed

A follow-up review inspects the changes since the last round, what they break and the callers they affect, and no longer reopens other accepted code when findings recur or the PR grows. A follow-up on an unchanged head only settles the open findings. When the changes since the last round cannot be shown, and in a continued full review, the reviewer still reviews the whole diff.

#### Why

The automatic boundary audit asked for a review of the whole PR whenever two heads in a row had blocking findings in one file, which kept converging review loops going for more rounds.

#### Decisions

The audit is deleted instead of getting a narrower trigger. The `oscillation` and `bloat` hand-backs still stop a loop that does not converge.

### feat(reviewerd): run split reviews with two concerns and refuse empty non-approving answers

#### What changed

A split review runs a correctness reviewer, which now also covers security, credential and isolation invariants, and a compatibility reviewer. The verifier still checks their candidates, and must show for each `medium` finding it keeps that production can reach the state and that the consequence lasts.

A single review or a concern reviewer that returns no findings and no resolutions without approving fails the job with `incomplete_review`. Under `review_mode: auto`, a `new-loop` review runs single.

#### Why

The separate security reviewer refused most split reviews, and the daemon ignored the refused verdict, so unreviewed code could be approved.

#### Decisions

A forced `review_mode: split` gets a new policy revision, because the revision covers the concerns that an approval requires. `auto` and `single` keep theirs. Stored `security.*` candidate IDs stay readable.

### feat(pair): calibrate medium review findings by reachability and harm

#### What changed

The review rubric asks every blocking `medium` defect to show that a real producer or caller can reach it and that the harm is material or lasting. Rare gaps in fail-closed best-effort heuristics and transients that heal by the next poll are `low` advisories or no finding.

#### Why

Reviewers blocked merges over states that no producer emits and glitches that the next poll repairs.

#### Decisions

The `blocker`, `high`, intent and `divergence` rules keep their force. Repeated wording elsewhere in the rubric is shortened because the embedded prompt had 217 bytes of headroom.

### refactor: remove retired v1 host and CLI shims

#### What changed

- The lane `gh` wrapper step manages only `~/.local/bin/gh`. It no longer looks for or removes `~/.local/bin/git-remote-foreman-relay`.
- `foreman-relayd` refuses a `relayd.json` that contains `git_base_url`, like any other unknown key.
- `foreman` and `pair` no longer read `FOREMAN_DAEMON_SOCKET`. Use `--socket` (`--foremand-socket` in `pair`) or `FOREMAN_SOCKET`.
- The Pair config keys `harness`, `model`, `effort` and `single_verify` are refused as unknown config keys, without a separate retirement message.

#### Why

These branches supported the v1 stack. Foreman v2 no longer produces or uses them.

#### Decisions

- Before rolling out, confirm that no active host has `git_base_url` in `relayd.json`, a `~/.local/bin/git-remote-foreman-relay` file, or a launchd plist or shell profile that sets only `FOREMAN_DAEMON_SOCKET`.

### refactor(contract): remove dead v1 ledger schema and stale docs

#### What changed

Removed the seven unreferenced JSON-ledger definitions from `command-results.schema.json` and the custom `timestamp` format validator that only they used. The contract and docs no longer mention `lane.json`, `foreman migrate`, `project-sync --config`, the `@vulcancodehq/foreman` package, the JavaScript `decisions()` API or the retired eval harness.

#### Why

Visual QA runs live in SQLite, so the JSON-ledger schema and its timestamp parser had no callers. The stale prose described behaviour that v2 does not have.

#### Decisions

Output format stays at version 2: the removed definitions described local v1 storage, never CLI output.

### refactor(distribution): remove format-1 and npm tarball receipts from the installer

#### What changed

`install.mjs verify` and `plan --previous` now reject `format: 1` receipts and receipts that name a `components.foreman.package` npm tarball. The source-ownership guide no longer describes either cutover.

#### Why

Those branches existed only to move hosts off agent-plugins releases and the retired npm package.

#### Decisions

Previous format-2 releases keep the relaxed asset checks and the `agy plugin uninstall pair` rollback that `foreman upgrade` uses.

### refactor(contract): remove the contract 1 migration diagnostic

#### What changed

`contract: 1` now fails with the generic unsupported-contract error instead of a dedicated migration message. The contract no longer carries version 1 migration guidance, and the macOS end-to-end fixtures no longer emit the deprecated `min_credits_usd` key.

#### Why

Contract version 1 is unsupported, so its migration branch and prose only added maintenance.

#### Decisions

Keep the negative `contract: 1` fixture, and keep accepting the deprecated contract 2 keys so existing files stay valid and Visual QA policy digests do not change.

### docs(rfcs): add RFC for foreman-investigate RFC mode

#### What changed

Added the verified canonical RFC `docs/rfcs/2026-12-31-foreman-investigate-rfc-mode.md` and indexed it under `## RFCs` in `docs/README.md`.

#### Why

Checking the verified RFC into `docs/rfcs/` gives the upcoming implementation Epic and its leaves a durable specification on `main` for `foreman lint` and `foreman refine` RFC grounding.

#### Decisions

- Extend `skills/foreman-investigate/` with a leading `--rfc` flag and progressively loaded `references/rfc-*.md` files rather than adding a 13th sibling skill.
- Use interactive `hc` terminals for cross-model verification with explicit fallbacks, keeping `foreman-cli` zero-Tokio and avoiding overlap with concurrent Epics.
- Include user-facing workflow documentation updates in `README.md`, `docs/skills.md`, and `docs/architecture.md` as part of delivery, and withhold auto-merge on doc-only RFC PRs.

### feat(investigate): add grounded private RFC drafting with --rfc

#### What changed

- `foreman-investigate` accepts a leading `--rfc` flag. It pins `origin/<default>`, completes six grounding checks and writes a private `Research-only (unverified)` draft outside Git.
- `--rfc` is refused with `--issue`, `--question` or `--commit`. Without it, the skill answers questions as before and opens no RFC reference.
- Documentation tests reject local paths and credentials anywhere in `docs/rfcs/`.
- Skill tests check the investigate skill's commands in every file and on every host.

#### Why

Founders need a repository investigation that checks blast radius, parity and production gates before it proposes a design. Checked-in RFCs reach the public mirror, so local paths and credentials must be caught before merge.

#### Decisions

- The skill, not `foreman context`, parses `--rfc`; context still returns the raw arguments unchanged.
- The workflow ends at the private draft. Independent verification and RFC check-in are separate changes.

### feat(investigate): verify RFC drafts with other models in hc

#### What changed

- `foreman-investigate --rfc` continues from its private draft into independent verification by models from other families, run in interactive `hc` terminals.
- Verifier defaults come from `foreman roles show --json`. The request can override models and efforts.
- Each verifier works in its own directory against the pinned commit. Findings are reconciled in up to two rounds by default, and the run ends with a private plan and a four-part Founder Handoff.
- Without `hc`, the session asks before it keeps the draft unverified or uses a same-family subagent.

#### Why

A model that checks its own proposals and citations shares its own blind spots.

#### Decisions

- Verification reuses `hc` terminals and adds no Foreman command or daemon call.
- Only Codex verifiers are sandboxed. Claude and Antigravity verifiers skip permission prompts and are kept read-only by their brief, which the setup summary discloses.
- The run stays read-only on the repository and GitHub. RFC check-in is a separate change.

### feat(investigate): check in approved RFCs and route them to filing

#### What changed

- After a verified RFC settles, the founder can approve its check-in in a later message. `foreman-investigate` then opens a documentation-only PR from its own worktree and leaves the merge to the founder.
- An unverified RFC is not checked in without another verification pass or an explicit founder exception.
- `/foreman` routes RFC requests to `investigate` with a leading `--rfc`, and `foreman routes` reports what each mode writes.
- `/foreman-file` cites the RFC in the Epic, warns when it is not on the default branch yet and handles `epic-rfc-missing`.
- `README.md`, `docs/skills.md` and `docs/architecture.md` describe the path from a question to a filed Epic.

#### Why

A verified RFC had no safe route from a private file to a reviewed specification and an Epic that cites it.

#### Decisions

- The Founder Handoff shows the plan's SHA-256 digest, so a check-in can prove that it uses the approved text. A formatter change needs approval too.
- RFC PRs are a standing exception to auto-merge in `AGENTS.md`.

### docs(rfcs): add RFC for Foreman v1 remnants removal

#### What changed

Added the verified canonical RFC `docs/rfcs/2026-12-31-foreman-v1-remnants-removal.md` and indexed it under `## RFCs` in `docs/README.md`.

#### Why

Checking the verified RFC into `docs/rfcs/` gives Epic #2309 and its leaves (#2310–#2313) a durable specification on `main` for `foreman lint` and `foreman refine` RFC grounding.

#### Decisions

- Scope Foreman v1 removal to four non-breaking leaves (#2311, #2312, #2310, #2313) covering dead JSON-ledger schemas and stale docs, format-1/npm installer cutover branches, retired host/CLI shims, and the `contract: 1` migration diagnostic.
- Retain deprecated contract-2 keys (preserving Visual QA `policy_digest` and contract §10) and recent v2 Pair/sidecar shims (`IGNORED_KEYS`, `leftover_role_keys`) out of this v1 cleanup wave.
- Withhold auto-merge on this doc-only RFC PR for founder review.

### fix(investigate): forward valid model and effort selectors to same-family verifiers

#### What changed

The same-family fallback in `foreman-investigate` now forwards `effort` to Claude's `Agent` and `reasoning_effort` to Codex's `spawn_agent`. On Antigravity it builds the `<Name> (<Effort>)` selector that `invoke_subagent` accepts. Every host omits a selector its tool rejects.

#### Why

Antigravity was told to pass the raw catalogue identifier, which its subagent tool rejects. Claude and Codex dropped the configured effort and had no instruction for a rejected parameter.

#### Decisions

The mapping lives in the skill reference and mirrors `subagent_model` in `crates/foreman-host-config`, so the `foreman roles show --json` schema is unchanged.

### refactor(contract): remove epic-verification-missing lint rule and closure-review production human-verification gate

#### What changed

- Removed the `epic-verification-missing` filed-spec lint rule from `contract/CONTRACT.md`, `contract/schema/command-results.schema.json`, `crates/foreman-contract`, `contract/fixtures/epic-verification-missing.yml`, `skills/foreman-file/SKILL.md`, and `docs/skills.md`.
- Removed the closure-review `production:` human-verification sub-issue gate in `crates/foreman-contract/src/closure.rs`, `crates/foremand/src/tracker_ops/close.rs`, coordinator closure playbooks, `enforcers.md`, and `docs/commands.md`.

#### Why

Unit, integration, and end-to-end tests, isolated Pair review, and independent closure review already verify delivered functionality. Requiring phrase-triggered `needs: human` verification sub-issues forced coordinators and `/foreman-file` to create redundant manual verification tasks under active Epics, blocking automatic Epic closure.

#### Decisions

- Retained `production:` parsing as non-gating (like `foreman:`) and kept the `production_items` telemetry column (`0` when a review omits `production:` notes, still counting accepted historical-format notes) so historical Epic closure records remain valid without a SQLite migration or telemetry schema break.
- Kept `foreman measure open-verification` unchanged as the explicit opt-in path for issues declaring performance confirmations, and kept `lane-production-step` unchanged so lanes never run ad-hoc production reads/writes.

### fix(contract): define v2 authority/status schema fields and fix loopback arming race

#### What changed

- `v2-status` declares the optional fields that a restricted host already reports: `disable_auto_merge`, `relay_policy_error`, `disable_visual_qa` and `visual_qa_required_by`.
- The new `v2-authority-show` definition describes `foreman authority show --json`, and the macOS E2E schema guard checks that command. `bootstrap-startup` shares its role and grant shapes, and still refuses `repo` in `authority`.
- The loopback GitHub changes an existing pull request and emits the matching event in one synchronous step.
- The telemetry check of the macOS E2E suite knows the `closure_review` and `closure_followup` records, and orders them by `created_at_ms`.

#### Why

A host with `disable_auto_merge` or `disable_visual_qa` set returned a `status` that its own schema refused, and `authority show` had no v2 schema.

The loopback GitHub ran `git merge-tree` between setting `autoMerge` and emitting `auto_merge_enabled`. A poll could see the armed pull request before its event, so the check that foremand armed once after the genuine review failed intermittently.

`foreman telemetry export` gained the closure records in #2305, and the suite would have refused an export that holds one.

#### Decisions

- A new pull request stays visible before its `opened` event, because the loopback steps already wait for the request that opens it.
- The schema additions are optional fields and a new definition, so they stay in output format 2.

### fix(pane-bridge): avoid re-sending StateUpdate to connected follower on successor open

#### What changed

Opening a successor pane no longer re-sends the current state to the follower that is still connected. A new primary follower and a promoted successor still get the latest state before any queued lines.

#### Why

The hub thread handles an open request asynchronously, while lines are queued at once. The connected follower could therefore get a duplicate state either before or after a new line, which made a hub test fail intermittently on Linux CI.

### docs(design): add 0005 autonomous workflow publication record and contract update

#### What changed

Design record 0005 specifies how an opted-in host can publish and land workflow-file changes without founder action. Design record 0003, the isolation guide and the contract's `workflow-founder-push` note now point to it. The default is unchanged: lanes cannot push `.github/workflows/*`.

#### Why

Autonomous sessions stop whenever a lane must edit a workflow file. The contract and design must change before the implementation.

#### Decisions

- Workflow tokens come from a separate, optional `workflow_app` and are issued only to the relay.
- Workflow policy lives only in root-owned host configuration, not in `.github/foreman.yml`.
- Five live sandbox checks gate production activation, not the default-off implementation.
- The contract version and lint rules do not change.

### refactor(packaging): derive binary release inventory from cargo metadata

#### What changed

`scripts/packaging/binary-inventory.ts` derives the release packages and executables from locked `cargo metadata`. Bundle staging, third-party notices and both native build workflows use it. The workflows call its `build` and `smoke` commands instead of listing packages and binaries. Root helpers and unreleased test crates stay explicit.

#### Why

Each new binary crate needed the same edits in `build-binaries.yml`, `release-binaries.yml` and several packaging scripts.

#### Decisions

The derived inventory is committed as `scripts/packaging/binary-inventory.json`, so tests and the publish job can read it without Cargo. `build`, `smoke` and `third-party-notices.ts check` compare it with live metadata and refuse any difference. Each command uses the snapshot of its `--repo-root`. `third-party-notices.ts update-inventory` refreshes it.

### feat(protocol): add inert workflow capability grants, lanes migration, and sidecar ping flags

#### What changed

Lane capability claims and lane records can carry a list of workflow file grants, each with an exact `.github/workflows/` path and a tier. The list holds at most 16 unique, sorted paths. Migration `0025_lane_workflow_grants` adds a nullable column for it to `lanes`.

`broker.ping`, `relay.ping`, `reviewer.ping` and `qa.ping` report `workflow_claims_supported: true`. No lane receives a grant yet.

#### Why

Every daemon must be able to read the new claims before the broker issues any workflow grant. Shipping the readers first lets hosts upgrade without interrupting running lanes.

#### Decisions

- Empty grants are left out of the token, so ordinary tokens keep their exact v1 bytes and older daemons still accept them.
- A lane row with corrupt or invalid grants fails to load instead of being read as having no grants or wider ones.
- `broker.ping` keeps its minimal reply for lane accounts and reports the flag only to the other roles.
- After migration 0025 is applied, this release is the oldest one that can open the database. Earlier releases refuse it with `MigrationOrderInvalid`.

### feat(broker): add Relay-only workflow_app token issuance and capability grant validation

#### What changed

`brokerd.json` accepts an optional `workflow_app`. Its App ID must differ from every other App, and its key is loaded into the same locked memory as the other keys.

The broker serves two new operations, `broker.workflow_push_token` and `broker.workflow_merge_token`, to the relay account only. The push token has write access to contents and workflows. The merge token adds pull requests.

`broker.capability.mint` accepts `workflow_grants`. `broker.ping` lists the repositories that are ready for workflow tokens in `workflow_app_repos`, except in replies to lane accounts.

#### Why

Publishing workflow files needs a GitHub permission that the lanes and control-plane Apps must never hold. A separate App that only the relay can use keeps that permission away from lanes and `foremand`.

#### Decisions

- Without `workflow_app`, the broker refuses workflow tokens and non-empty grants, and everything else behaves as before.
- A repository is ready only when it is allowlisted, its owner has a `workflow_app` installation and the key is loaded. Token requests, `broker.ping` and grant minting share this check.
- Unsorted, duplicate, invalid or excess grants are rejected, not repaired.
- Failed workflow token requests report the HTTP status but not GitHub's message.
- `foremand` does not send grants yet.

### feat(contract): add zero-Tokio workflow YAML subset, trigger validator, and Tier 2 gate

#### What changed

`foreman_contract::workflow_gate` decides whether a lane may commit a workflow file under a Tier 2 grant on a PR-only host. It accepts a strict YAML subset and only triggers that cannot run the file before merge. Tier 1 grants are refused for now, and nothing calls the gate yet.

#### Why

Autonomous sessions need to publish workflow edits for founder review without running lane-authored definitions first. The rules come from [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

#### Decisions

- Anchors, aliases and tags are found by parsing the file again with `&`, `*` and `!` masked. The two results match only when those characters are ordinary text, so shell scripts pass without a second YAML scanner.
- Unknown job and step keys are refused. Outside a mapping, `on` may name only `workflow_dispatch`.

### feat(contract): add Tier 1 workflow diff classifier, PR landing verdicts, and historical fixtures

#### What changed

`foreman_contract::workflow_gate` now accepts Tier 1 workflow commits after comparing each file with its live default-branch version. `classify_workflow_pr` says whether a PR that changes workflows may land unattended: `NoWorkflowChanges`, `Tier1Eligible`, `FounderHold` or `Unknown`. Nothing calls either function yet.

#### Why

Autonomous sessions need to publish and land routine CI edits without gaining secrets, write tokens or new runners. The rules come from [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

#### Decisions

- An existing call to a reusable workflow must keep its `uses`, `with` and `strategy`, because the called file can take its runner from an input.
- A `runs-on` that reads `needs` is refused, because an unlocked job could then choose the runner.
- An existing unpinned action may stay in its job, but a second use of it counts as added and must be pinned.
- `Unknown` takes precedence over `FounderHold`, and repeated entries for one path are `Unknown`.

### feat(reviewerd): add workflow security checklist and comparison-level workflow panel

#### What changed

- A review of a PR that changes `.github/workflows/` or `.github/foreman.yml` now carries a workflow security checklist. Every reviewer of a split review and its verifier get it too. Other prompts are unchanged.
- The root-owned `/etc/pair/reviewerd.json` accepts an optional `workflow_panel`. For a comparison that changes those files, it replaces `panel`, and the primary reviewer plus every entry must approve before `Pair review` succeeds.
- `reviewer.ping` reports `workflow_panel_tracks`, and `foreman-coordinatord` refuses to start when `pr_job_allowance` is below it.

#### Why

A workflow file runs with repository credentials, so a change to one needs a stricter review than ordinary code.

#### Decisions

- One function decides the policy of a comparison from its head, merge base and full list of changed files. Reviews, discussions, publication, restarts and merge plans all use it.
- With a `workflow_panel`, an incomplete list of changed files leaves the comparison undecided: no review starts and no success is published. Without one, the reviewers are the same either way, so such a PR only gets the checklist.
- The policy revision of a workflow change covers the checklist text. A workflow change approved before this release needs another review. Other approvals stay valid.
- A reviewer listed in both panels must have the same profile in both. A request for a reviewer that the comparison does not require is refused before it spends any allowance.
- A merge plan judges the comparison it was asked about and lists only verdicts on that comparison. An approval from before panels were recorded counts only for an ordinary change with one required reviewer.

## 0.340.0 — 2026-12-31

### feat(pane-bridge): carry harness, model, skill and issue metadata

#### What changed

- `vps-observe` shows the skill of lanes, the issues and harness of review jobs and Visual QA assessments, and the role, harness and model of `generation_start` lane log records.
- `foreman-pane-bridge` reads these fields from both sources. A resumed lane, or one on another route, no longer keeps the model and harness of its last generation.
- The bridge can name the issue of a pull request if all its tracked attempts agree on one.

#### Why

Logos and pane names need these facts, which Foreman already reports but the bridge and the observer dropped.

#### Decisions

- `state.json` stays at version 1, and older files load without the new fields.
- Unknown harness, role or skill values never drop an otherwise valid row or record.

### fix(ci): install pnpm deps in routed-parity and align v2 schema-guard map

#### What changed

The `routed-parity` job installs the pnpm dependencies before it runs the loopback tests.

The macOS E2E schema guard checks `foreman authority check` against `v2-authority-check`. It no longer checks `foreman authority show`, and lists it with the other commands that have no output schema.

#### Why

The loopback tests load `ajv` through the schema guard, so `routed-parity` failed with `ERR_MODULE_NOT_FOUND`. The guard also compared `authority show` with the legacy `authority-show` schema, which the v2 output does not match, so `loopback-visual-qa-and-delegated` failed.

#### Decisions

- `authority show` stays without a schema until the contract defines its v2 output.

### test(macos-e2e): add schema guard, check-failed wake, PEM compaction, and isolation checks

#### What changed

The offline macOS suite now:

- validates the JSON output of 12 `foreman` commands against `contract/schema/command-results.schema.json`, and records the commands without a schema in its private diagnostics;
- fails the CI check of a parked, armed pull request, resumes the lane with `--reason check_failed`, and merges the reviewed fix;
- prints a private key split over several records of stdout and stderr, and checks that logs, stored files and debug bundles hold no part of it;
- checks that the `foremand` launch agent sets `SessionCreate`, and that Seatbelt closes a TCC-protected folder and `/Volumes` to a lane.

#### Why

These paths cross process and account boundaries that the Rust tests cover only in parts.

#### Decisions

- The `macos-e2e` job installs the Node dependencies before it prepares the fixtures.
- Only output of the installed CLI that exited with 0 is validated. Unit tests replace the CLI with partial synthetic output.
- A schema violation, malformed JSON included, ends a poll at once and survives lane cleanup.
- The text that `launchctl print` shows for a created session is only a diagnostic, because it is not verified on `macos-15`.

### test(macos-e2e): cover provider routing, resume policy, and backend-only doctor

#### What changed

- The loopback lifecycle scenario exhausts `claude` and checks the refusal of `--route primary`, the failover to a route of a provider from `/etc/foreman/providers.json`, and the return after `capacity-clear`. It also checks that `resume_thread_policy: fresh_on_clean_checkpoint` starts a new conversation for a lane resumed after a failed check.
- The isolation scenario checks which `model-env.json` files `lane-exec` refuses as `foreman-routed`. The provisioning scenario checks that `foreman doctor --strict` passes with `disable_visual_qa: true`.

#### Why

These behaviors depend on root-owned files, separate accounts and a restarted daemon, which the Rust tests replace with fakes.

#### Decisions

- Every changed file is restored on its own, also after an interruption, and a failed restoration is reported beside the failure that came before it.
- While `disable_visual_qa` is set, the suite waits with `foreman ping`, because `v2-status` does not declare that setting.

### test(macos-e2e): cover pr-only, spoofing, clean-merge, and split-review refusals

#### What changed

- The loopback lifecycle scenario runs a lane while `foreman-relayd` and `foremand` are PR-only. The relay refuses `gh pr merge` and `enablePullRequestAutoMerge`, and `foremand` refuses `foreman rearm`. The relay refuses `markPullRequestReadyForReview` in both modes.
- A routed lane's capability cannot open, create or push the branch of the primary lane's issue. No refused request reaches GitHub.
- A passing `Pair review` check of another App arms nothing. The only arming follows the reviewer's own check.
- `foreman rearm` refuses to merge a head that GitHub calls clean while a check from `required_checks` is missing.
- A split review with one failed concern fails its check and arms nothing. The lane merges after the review of its next head passes.

#### Why

These refusals cross separate accounts and daemons, which the Rust tests replace with fakes.

#### Decisions

- The loopback reviewer runs with `review_mode: auto`, so that a `complexity: high` label splits one review without a restart.

### test(macos-e2e): cover refinement reader, pane-bridge, and base-tree pruning

#### What changed

- `foreman refine pass-state` runs beside a real pending `foreman events` reader. A second reader and a cursor that goes back are refused, and a second event on the same live stream advances the cursor without losing the reserved issue.
- `foreman-pane-bridge` mirrors a live lane, review and Visual QA assessment into the panes of a stub `hc`, and ends with 0 on SIGTERM.
- `foreman-diagd` holds four new base trees and keeps the three newest after a restart.

#### Why

These steps need the installed programs and live sockets, which the Rust tests replace with fakes.

#### Decisions

- The fake GitHub holds its answers until the bridge shows the review and the assessment, because the bridge opens panes only for work that still runs.
- The pruning step restarts `foreman-diagd` instead of waiting a minute for its maintenance, and once before the builds to keep that maintenance away.

### test(macos-e2e): cover Visual QA v2 ordering, rejection, pass reuse, and main health

#### What changed

- The loopback Visual QA scenario checks that every assessment of a head starts only after `Pair review` approves it, to the millisecond, and that a new head with the same pixels reuses the pass without the vision model.
- A lane runs while the contract and the branch rules require `Visual QA`. The vision model finds a blocking discrepancy on its first head, so `Visual QA` fails, `foremand` reports `check_failed`, and the head stays unmerged after `Fixture CI` passes. The resumed lane pushes a head that passes and merges.
- That lane is planned and launched while `main` is failed, which `foreman status` reports. A newer passing run clears the failure through the catch-up read, although GitHub still lists the failed run.
- Changes to `foreman-cli` now also select the live `webhook-races-and-conflicts` suite.

#### Why

These steps cross `foremand`, `foreman-reviewerd`, `foreman-qad` and `foreman-diagd`, which the Rust tests replace with fakes.

#### Decisions

- The scenario checks that a rejection blocks the merge, not the arming. `foremand` arms at the approval, while the assessment still runs.
- The scripted vision rejects a screen by the size of its change, because its input names no pull request.
- The fake GitHub keeps the latest run of each check suite, as GitHub does.

## 0.339.0 — 2026-12-30

### feat(status): show advisory default-branch health per repository

#### What changed

- `foreman status --json` adds an optional `main_health` object to each `repos[]` entry: the newest default-branch commit, the last one that passed or failed with its open incident, and the same for the declared release checks.
- `foreman status` prints one advisory line for each repository that has this object.
- `foremand` evaluates it from its stored commits and cached configuration, without a GitHub request. The field is absent when either is missing.

#### Why

Default-branch failures are advisory and no longer appear in the plan, and the watcher announces no failure that was already there at its first observation. Nothing showed an operator at startup that the default branch was red.

#### Decisions

- Default-branch health changes neither the exit status nor what the plan admits.
- Only release checks declared in `.github/foreman.yml` are evaluated. Releases detected from workflow files are left out.
- `bootstrap` shares the schema definition but does not populate the field.

### feat(cli): auto-resolve issue targets to Epics or single issues

#### What changed

- `bootstrap`, `plan`, `reconcile`, `refine`, `handover`, `recovery-prompt`, `launch` and `resume` accept a repeatable `--target <ISSUE>`. An Epic or an issue with open sub-issues resolves to `--under`, and any other open issue to `--issue`. Several targets form a union.
- `bootstrap` reports the result in the optional `resolved_targets` field when `--target` or a bare issue was passed.
- `/foreman coordinate` hands plain issue references off as `--target`, and the coordinator reports and carries the resolved scope.

#### Why

Naming an Epic as "issue 2128" scoped the coordinator to the container itself instead of its descendants.

#### Decisions

- A target that is not an open work issue or fails lint exits 2 and asks for `--under` or `--issue`.
- Explicit `--issue` and `--under` keep their meaning and cannot be combined with `--target`.

### fix(contract): match the remaining command schemas to v2 output

#### What changed

The `stop`, `retire`, `rearm`, `disarm`, `capacity` and `capacity-clear` definitions in `command-results.schema.json` describe the JSON the commands emit. `notify` accepts only its two v2 shapes. The v1 definitions that nothing else used are gone, and `OUTPUT_FORMAT_VERSION` is `2`.

The visual assessment page says that `visual_qa.incremental_rounds` is deprecated and ignored.

#### Why

These schemas still described version 1 results, so they rejected valid `output:2` JSON. The page described a setting that Foreman ignores as if it worked.

### fix(docs): remove stale Pair delegation docs and dead wrappers

#### What changed

- The architecture, isolation and Visual QA pilot docs no longer describe the retired Pair delegation keys as active.
- `foreman-reviewerd` and `foreman-runtime::subprocess` no longer export env-allowlist helpers that nothing calls.
- `foreman-bench` uses the default mirror authentication of `LaneLifecycle` and no longer depends on `foreman-git`.

#### Why

The closure review of Epic #2132 found these leftovers. Runtime behaviour does not change.

### fix(foremand): normalize blank check issuers and unknown App IDs

#### What changed

Live, webhook and delta check runs now use the same issuer rule: the App slug, or the App name when the slug is missing or blank. A check run whose App ID is missing, invalid or zero now has no App ID, so a PR check summary names only a real competing App.

#### Why

A delta check run with a blank slug lost its issuer even when the App had a name. A check run without a usable App ID was reported as `GitHub App 0`, which could hide a real competing App.

### fix(ci): start tracker lint without foreman service accounts

#### What changed

The scheduled `Tracker` workflow starts its temporary `foremand` with a private broker socket path and a `drop_uid_gid` lane identity. It no longer needs the `foreman-broker` or `foreman-lane` OS accounts.

#### Why

GitHub Actions runners have neither account, so `foremand` exited before the workflow could lint the tracker.

#### Decisions

- Use the existing `--broker-socket` and `--config` flags. `foremand` still refuses to start without the accounts when it uses the system broker socket or the default lane identity.

### fix(foremand): trust only the reviewer App in goal outcomes

#### What changed

The planning snapshot now applies the same `Pair review` rule as the rest of `foremand`: only the latest run of the configured Reviewer App counts. Other checks are kept as before.

#### Why

The snapshot copied every stored `Pair review` entry. A run from another App, or an older failed run next to a newer passing one, could switch a goal between `waiting` and `unresolved`.

#### Decisions

- Pull request checks in the snapshot carry only a name and a state. Nothing reads their optional `issuer`, `run`, `job` and `url` fields, and the snapshot schema is unchanged.

### fix(ingress): deduplicate superseded check runs on GitHub fetch and record main-health sweep changes

#### What changed

- Deduplicated fetched GitHub check runs in `read_commit_checks` after collecting all pages and before appending combined commit statuses, dropping strictly lower check-run IDs among fully identified ordinary check runs sharing `(name, issuer, app_id)` while preserving highest-ID ties, ambiguous rows, commit statuses, and `Pair review` runs.
- Updated `Store::merge_main_health_read` to return `MainHealthMerge { confirmed, changed }` by comparing stored and effective persisted commit windows inside the existing write transaction (ignoring incidental check order) and skipping redundant rewrites when nothing changed.
- Recorded `main_health_changed` in catch-up sync findings (`DeltaSyncer::refresh_main_health`) whenever a sweep modifies persisted default-branch health.

#### Why

During the seven-day verification in #1961, manually re-dispatching a failed or cancelled `main` CI check created a second workflow run on the same commit. Although the webhook recorded the recovery, the next catch-up health read fetched both check runs, restored the older failure alongside the newer success, and re-announced a duplicate `health_changed` incident. Ordinary pull request checks fetched through the same reader shared the vulnerability, and default-branch health mutations were omitted from `catch-up sync findings`.

#### Decisions

- Keyed ordinary check-run deduplication on `(name, issuer, app_id)` using the check-run ID as the local ordering convention, assuming independent monitored gates on a commit have distinct names and avoiding extra GitHub API calls for workflow IDs.
- Left webhook check upserts untouched; the next clean catch-up read repairs any already polluted main-health commit windows.

## 0.338.1 — 2026-12-30

### fix(foremand): isolate launch checkouts from inherited Git state

#### What changed

When `foremand` sets up a workspace checkout as its own account, Git no longer sees inherited `GIT_*` variables or the user's global configuration, and repository hooks do not run.

#### Why

An inherited `GIT_DIR` or `GIT_WORK_TREE` could redirect the setup to another repository, and an inherited template directory could install and run hooks in the new checkout.

### fix(foremand): settle stopped lanes whose macOS process group has exited

#### What changed

A `term` stop now settles a lane when macOS refuses to signal its process group because every member is a zombie or still exiting. The lane reaches `exited` and releases its build slots, port lease and temporary directory.

#### Why

macOS `killpg` returns `EPERM`, not `ESRCH`, for such a group. Foreman read every `EPERM` as a live survivor, so the lane stayed `running` and kept its resources.

#### Decisions

The check reuses `is_exited_group_denial` from `foreman-runtime`. A failed process-table scan, an invalid group or any live member still counts as a survivor. Linux behaviour is unchanged.

### fix(qa): reuse unchanged approved_design passes without calling Vision

#### What changed

The native Visual QA screen pipeline now reuses a completed passing run as soon as the full reuse key matches. It no longer compares pixels or calls the Vision model, even when the approved design differs from the screenshot. Only runs that carry the current `deterministic_routing_version` qualify. A missing or different marker, or a failed lookup, leads to a fresh assessment.

#### Why

A reuse hit still went through the pixel comparison against the approved design. Designs rarely match a capture within tolerance, so unchanged screens cost another model call and could turn a pass into a failure.

#### Decisions

- The marker check reads the `result_json` that the lookup already returns, so the store, its schema and the reuse key are unchanged.
- A failed lookup logs a warning and counts as a miss instead of stopping the run.

### fix(pair): read settled PR state before watching events

#### What changed

Without `--since-seq`, `pair wait-checks` and `pair land` read the pull request's stored state and the event cursor together before they subscribe. They exit at once with the documented status code when the requested head has already settled, or when the pull request has a different head. Otherwise they wait for events after that cursor.

`foremand` serves this read as `pr.status` on the founder and lane sockets. On the lane socket, the capability limits it to the lane's repository and, once the lane has a recorded pull request, to that pull request.

#### Why

Both commands started at the current event cursor without checking the current state. Check, merge and close events fire once, so a head that had already settled hung until the timeout.

#### Decisions

- One SQLite read transaction returns the lane's pull request binding, the state and the cursor, so no transition can fall between them.
- An error or malformed response from `pr.status`, unreadable stored checks, or invalid stored repository configuration exits `2`. The commands never fall back to the event stream.
- A stored merge or close settles only the requested head. If another head merged, the commands report `head_changed`.
- `wait-checks` now exits `9` (`closed`) for a closed pull request and for a close event, as `land` does.

### fix(foremand): keep late-conflict disarms from raising alerts

#### What changed

`foreman disarm --late-conflict` now stores the PR's head and the blocking issue before it switches auto-merge off on GitHub. While that head stands, the PR raises no `disarmed` or `clean-disarmed` alert. Alerts resume when the PR gets a new head, is armed again or closes, and when GitHub refuses the disarm.

#### Why

Foreman kept no record of a late-conflict disarm, so PRs held on purpose raised false alerts and misleading founder notices.

#### Decisions

- Markers live in `repo_watch_state` under `late-conflicts:<repo>`, so no migration is needed.
- Storing a pull request clears its outdated marker in the same transaction.

### fix(foremand): count only the reviewer App's Pair review checks

#### What changed

Webhooks and delta sync now store the numeric GitHub App ID of each check run. Everything in `foremand` that reads `Pair review` uses one rule: only runs named exactly `Pair review` from the configured Reviewer App count, and the one with the highest ID decides. This covers automatic arming, the `rearm` sweep, the direct merge of an already clean PR, `pr-ready`, `pr.status`, Visual QA, held acceptance gates, lane wakes, pull request attention, `reconcile` and the PR-only hand-back.

#### Why

The readers did not check who reported `Pair review` and disagreed on letter case and on which of several runs wins. A run from another App, or a stale one, could count as an approval or hide a real one.

#### Decisions

- An unknown Reviewer App, a run without an App ID and a run from another App never count, neither as an approval nor as a failure.
- Runs that share the highest ID, or have none, must all pass. One pending run keeps the review pending, and any other result rejects it.
- Checks stored before the upgrade have no App ID. A newer stored run of the same issuer keeps the review pending, because its result is unproven, and a stored approval counts again only after the next sync of that head's checks or a new `Pair review` delivery.
- A webhook replaces a stored run only when the run ID matches, or when the name, issuer and App ID all match. A stored check without an App ID therefore stays until the next sync of that head's checks.
- A fetched list of checks is discarded when another check update for that pull request was applied while the list was being read. Otherwise it replaces the stored list. A discarded list is fetched again, at most twice, and then left to a recovery sync.
- Reviews fetched with a discarded list still apply, except when they would clear the last request for changes. Those wait for a list that applies, so that the pull request is never armed on outdated checks.
- When `Pair review` is required, automatic arming checks the stored approval again right before it arms. A review requested again in the meantime stops it.
- The snapshot schema is unchanged. The App ID is stored only in `foremand`'s own pull request row.

### fix(cli): retain doctor output when a descendant holds pipes open

#### What changed

`foreman doctor` and `foreman upgrade` now run their bounded commands through `foreman_ipc::cmd::run_command_bounded`. Output already read is returned with the exit status when a descendant keeps stdout or stderr open after the command exits. The sanitized environment, timeout error and 256 KiB cap for each stream are unchanged.

#### Why

The previous reader threads discarded all captured output when a pipe stayed open for more than 500 ms after exit, so a successful command could appear to have printed nothing.

#### Decisions

- A zero timeout now fails without starting the command, and a pipe read error is returned instead of ignored. Both follow the shared helper.

### fix(foremand): make lint wait for the startup sync and fail when it did not succeed

#### What changed

- `foreman lint <REPO>` waits for the repository's startup sync. It exits `2` if that sync failed or is paused because the GitHub quota is exhausted, until a later sync of the repository succeeds.
- The Tracker workflow relies on that wait instead of searching the daemon log for a message that no longer exists. It prints the log and exits `2` on a runtime failure or a failed catch-up sync.

#### Why

The workflow linted an empty ledger while the startup sync was still running or after it had failed, so it reported a missing configuration instead of the tracker's findings or the sync failure.

#### Decisions

- `launch`, `launch.queue`, `bootstrap` and `bootstrap.startup` still continue after a failed or paused startup sync. Only `lint` refuses.
- A sync that fails after the repository has synced since startup does not make `lint` refuse.

### fix(foremand): keep test daemons off the host's sidecar sockets

#### What changed

In test builds, `ForemandBuilder` places sidecar sockets that a test does not configure in the test daemon's control directory. It refuses to start with `InvalidConfig` when a sidecar or broker socket resolves under `/var/run/foreman`, or cannot be resolved, unless the test calls `allow_system_sidecar_endpoints`. The new `SidecarEndpoints::in_dir` replaces the partly isolated endpoints that tests built from the system defaults.

#### Why

On a Mac with Foreman installed, tests that omitted some sidecar endpoints could poll the running sidecars or send them cancellation requests.

#### Decisions

- The default and the refusal exist only under `test` or the `test-support` feature. Release builds of `foremand` keep the system socket paths.
- A test that sets its own `broker_socket_path` still reaches that broker without naming the other endpoints.
- The refusal also compares directory identity, so another spelling of `/var/run/foreman` on a case-insensitive volume is refused. The shared path check that production clients use is unchanged.

### refactor(contract): match verify, finding, resume and authority schemas to v2 output

#### What changed

The `verify`, `finding`, `resume`, `founder-notice`, `founder-approval` and `issue-intake` definitions in `contract/schema/command-results.schema.json` now describe the JSON that Foreman emits. Each one rejects unknown properties.

The version 1 definitions that only those commands used are gone, including `AuthorityDecision`, `Incident` and `RecordedFinding`. The command reference no longer lists `budget.*` and `evidence.*` fields that `foreman resume` does not return.

#### Why

These commands still had version 1 schemas, so their real output failed validation. End-to-end and daemon tests now validate that output against the schemas.

#### Decisions

The output format stays at 2 because the emitted JSON is unchanged. `ResumeEvidence`, `resume-launcher` and `ArchivedArtefact` stay because `notify` still references them.

### fix(contract): match nine more command schemas to v2 output

#### What changed

The output format 2 schemas for `alert`, `decide`, `hold`, `design`, `issue-write`, `pr-close`, `pr-ready`, `measure-claim` and `measure-import` now accept the JSON that Foreman v2 emits. They reject retired v1 fields such as `argv`, `reland` and the `founder in session` authority string. CLI end-to-end tests validate real output from all nine commands.

#### Why

The schemas still described v1 shapes, so consumers validating real command output would reject valid results.

#### Decisions

The four tracker commands that report authority share one `v2-tracker-authority` definition. CLI output is unchanged.

### fix(contract): align the command error schema with live CLI errors

#### What changed

`contract/schema/command-error.schema.json` is now `urn:foreman:output:2:command-error`. It accepts `exit` 1 or 2 and an optional non-empty `code`, and no longer accepts the retired `deferred` property. Tests validate the JSON that the CLI prints for daemon errors, tracker conflicts, origin mismatches and lane `gh` wrapper findings.

#### Why

The schema allowed only `exit: 2` and rejected `code`, so real coded errors and exit 1 findings failed validation.

#### Decisions

`exit: 1` is not tied to a particular `code`, because some findings carry none. CLI output and exit statuses are unchanged.

### refactor(qa): delete the dead PR check pipeline

#### What changed

- `foreman-qa` no longer has `run_pr_check`, its request and outcome types, or `CaptureWorkKind::PrCheck`. The live capture types moved to the `capture` module and keep their crate-root exports.
- `foreman-store` no longer has the `PrCheck*` types or the `claim_pr_check`, `update_pr_check_for_run` and `get_pr_check` methods.
- `foreman-qad` sends every capture as `diag.replay`.

#### Why

Nothing called this pipeline. `foremand` schedules PR checks and `foreman-diagd` runs them.

#### Decisions

- The `pr_checks` table, its migration and the startup recovery of its running rows stay, so existing databases behave as before.

### refactor(github): delete the unused commit publisher

#### What changed

`foreman-github` no longer has the `commit` module, its `GitHubClient` wrappers or `GitHubError::HeadOidMismatch`. `foreman-reviewerd` drops the matching arm in `was_refused`.

#### Why

Nothing called the publisher. Lanes publish commits through `pair push` and the relay, which are unchanged.

#### Decisions

The tests for GHE GraphQL routing and for shared installation quota, mutation pacing and ETag isolation stay. They now call `graphql_mutation` directly, and the quota test moved to `rate_limit_governor.rs`.

### refactor(coordinator): budget rendered startup skill bytes directly

#### What changed

The startup budget test compares the rendered startup skill and reference files with a byte ceiling for each host. `test/fixtures/startup-context.json` is deleted.

#### Why

Nothing validated the hand-maintained CLI payloads in the fixture, so they could drift from real output unnoticed.

#### Decisions

Each ceiling is the previous 27,500-byte total minus the fixture's rendered bytes for that host, so no host budget is relaxed. Live `bootstrap --startup` and `handover` output sizes are not measured by this test.

### chore(pair): delete retired runner schemas

#### What changed

Pair no longer packages `skills/discussion.schema.json`, `skills/findings.schema.json` and `skills/verification.schema.json`. The provenance inventory, READMEs and distribution test no longer list them.

#### Why

The schemas belonged to the retired Node.js runner. `foreman-reviewerd` builds in its own output schemas, so nothing read these files.

### refactor(pair): ignore the unused sudo-delegation settings

#### What changed

Pair ignores `reviewer_runner`, `reviewer_user`, `broker_runner`, `broker_user`, `qa_runner` and `qa_user` in saved config and launcher files, whatever their value. `pair config show` no longer lists them, and `pair config get`, `set` and `unset` refuse them as unknown keys. The config schema marks them as deprecated and no longer requires `qa_runner` and `qa_user` together.

#### Why

The native socket sidecars replaced sudo delegation, so nothing read these settings. Existing files that contain them still load.

### refactor(reviewerd): delete the unused scrubbed env builder

#### What changed

`foreman-runtime` no longer has `ScrubbedEnvBuilder`, and `foreman-reviewerd` no longer has `build_scrubbed_backend_env`. Tests that only covered them are gone.

#### Why

Only tests called them. Reviewer backends build their environment through `build_scrubbed_backend_env_for`, which is unchanged.

### refactor(foremand): store lane logs through TranscriptDir

#### What changed

`LaneLogDir` delegates opening, tail repair, listing and removal of lane logs to
`foreman_ipc::transcript::TranscriptDir`. `TranscriptFile` gains a shrink-only `truncate`.

#### Why

Both types implemented the same private-file checks and tail repair.

#### Decisions

- `LaneLogDir` still creates a missing `logs/` parent at `0700`, through the opt-in
  `TranscriptDir::with_private_parent`. `TranscriptDir` keeps its `0755` default for other callers.
- `LaneLogDir` refuses a file name that is not a canonical `<uuid>.jsonl`.

### refactor(foremand): default mirror authentication to a no-op provider

#### What changed

`LaneLifecycle` no longer reads `FOREMAN_GITHUB_TOKEN`, `GH_TOKEN` or `GITHUB_TOKEN` from the process environment when no mirror authentication provider is supplied. It uses a no-op provider instead, so a private fetch without an explicit provider fails closed. `EnvMirrorAuthProvider` is removed.

The `foremand` startup wiring is unchanged: the token named by `--github-token-env` (`FOREMAN_GITHUB_TOKEN` by default) and broker installation tokens still reach mirrors through `ControlPlaneTokenProvider`.

#### Why

The fallback was undocumented and hid which credential a mirror fetch used.

### refactor(foremand): replace the workspace deleter trait with a test UID lookup

#### What changed

`OsRestrictedWorkspaceDeleter` is now used directly by the daemon builder, lane lifecycle and workspace reclaim. The `RestrictedWorkspaceDeleter` trait and its re-exports are gone. Tests inject UID results through a lookup hook that exists only with the `test-support` feature.

#### Why

The trait had one real implementation and existed so that one test could override user lookup.

#### Decisions

A test lookup makes startup UID verification run against the hook. Commands issued through an injected runner still skip the operating system lookup, so tests can keep using fake user names. Production lookup and ownership checks are unchanged.

### refactor(ipc): share the verified pull request cache between sidecars

#### What changed

`foreman-qad` and `foreman-reviewerd` use one `VerifiedPulls` cache from `foreman-ipc`, behind the `async-server` feature. Named-head checks, the 512-entry bound and the observation fence are unchanged.

#### Why

Two near-identical copies of a security check could drift apart.

## 0.338.0 — 2026-12-30

### fix(reviewerd): decode full performance decisions in merge plans

#### What changed

`reviewer.merge_plan` decodes the performance decisions that `foremand` publishes, including each obligation's workload, budget and observations. A passing decision can now arm a merge. Decisions that are malformed, for another head, from another issuer, superseded or not passing still block it.

#### Why

`foreman-reviewerd` accepted only a `verdict` on each obligation and rejected every other field, so every real decision with an obligation was reported as `decision-unreadable`.

#### Decisions

- `foreman-reviewerd` uses the `foreman-protocol` decision types instead of its own copies, so the producer and the reader share one shape.
- A published decision must match the contract schema before it is decoded, so one with missing required fields is unreadable and blocks.
- Locally stored obligations in the old shape are unreadable and block. No real decision could have been stored in that shape.

### fix(upgrade): run service commands through /usr/bin/sudo

#### What changed

`foreman upgrade` runs its elevated service commands through `/usr/bin/sudo` instead of the first `sudo` on `PATH`.

#### Why

A `sudo` earlier on `PATH` could intercept the administrator's credentials. The other elevated commands already use the absolute path.

### fix(cli): honour PAIR_RELAY_UID in relay-gh

#### What changed

`foreman relay-gh` reads `PAIR_RELAY_UID` as the expected UID of the relay socket peer. An empty, non-numeric or out-of-range value exits `2` before the CLI connects. When the variable is unset, the expected UID is resolved as before.

#### Why

`pair push` already honoured the override, so a relay on a custom `FOREMAN_RELAY_SOCKET` under another account worked for `pair push` and failed for `relay-gh` with a peer UID mismatch.

#### Decisions

`relay-gh` uses the same UID parser as `pair`. The error names the variable and does not repeat its value.

### fix(handover): return newest goal findings and disclose truncation

#### What changed

`foreman handover` and `foreman recovery-prompt` select findings in the goal scope before applying the 200-finding cap, and list them newest first. When more findings match, JSON sets `findings_truncated: true` and the Markdown ends its findings section with a `- Truncated:` line.

#### Why

Handover read the 200 oldest findings in the repository and filtered them by goal afterwards. Once a repository held more than 200 findings, newer ones never reached handover or recovery prompts, and nothing said so.

#### Decisions

- `findings_truncated` is optional and omitted when false, so output format 2 is unchanged.
- `foreman finding --list` keeps its ascending order.

### fix(ingress): use one commit-status issuer across webhooks and sync

#### What changed

Status webhooks and delta sync now derive the issuer of a commit status with the same function: `status:<login>`, from the webhook `sender` or the REST `creator`. A missing or blank login leaves the issuer absent, which health reports as `unknown`.

#### Why

Webhooks preferred the commit author, so one commit status became two checks with different issuers. The stale one could hold up arming and main-health recovery.

#### Decisions

- An absent issuer is stored as no issuer, as it is for check runs, instead of the invented `status:github`.
- Without an issuer, a check run and a commit status of the same name stay separate; the run id tells them apart.
- A `{name, app}` health entry never matches a check without an issuer, even for an App named `unknown`.
- Failures saved with `status:github` are read as `unknown`, so they still recover after an upgrade. Failures saved under a commit author are not remapped, because the author does not show who created the status.

### fix(foremand): round scaled Visual QA references and validate gate markers

#### What changed

`foremand` rounds `viewport.width * scale` and `viewport.height * scale` before it compares them with the reference PNG, for viewport and full-page references. It rejects a PNG or an expected size with a zero side.

It reads the Visual QA gate and classification payloads only from the line after a whole-line marker, with LF or CRLF line endings. It revokes an automatic pass only when the gate's `external_id` names a positive pull request number and the current head.

#### Why

A fractional scale such as 2.75, or a product such as 800 × 1.1, never equalled the integer size of a valid PNG, so every such screen was dropped. Marker parsing missed CRLF text and accepted quoted markers, and revocation accepted any `external_id`, unlike `foreman-qa`.

#### Decisions

`foremand` keeps its own small parsers rather than depending on `foreman-qa`, which would add `png` and `rayon` to its dependencies.

### fix(diagd): keep the warm browser shim alive while replays use it

#### What changed

A replay that needs another Playwright or browser version now waits until every active tab and replay lease on the warm shim ends. Later requests queue behind the waiting switch. Cancellation, the replay deadline and daemon shutdown all end the wait.

#### Why

`foreman-diagd` shares one warm shim across concurrent replays. A replay pinned to another version used to kill the shim, which failed the tabs still open on it.

#### Decisions

Version switches are serialized over one shim instead of pooling shims, so memory use stays bounded. The timeout of a replay against a supplied `app_origin` now includes the wait for the browser.

### fix(qa): require deterministic evidence for non-blocking Visual QA routes

#### What changed

Visual QA no longer copies the six non-blocking routing claims from the Vision response. A finding is pre-existing only when its region matches the merge-base pixels. Empty or out-of-bounds regions and unknown evidence make the assessment inconclusive. Claims that a finding is superseded, undeclared, tolerated or missed earlier keep it blocking. Each recorded run carries `deterministic_routing_version`.

#### Why

One wrong boolean from the model could turn a real UI regression into a passing verdict.

#### Decisions

The pipeline has no input that can prove the superseded, undeclared, tolerated or missed-earlier claims, so they fail closed until that evidence is available. A merge-base PNG that does not decode counts as missing and does not abort the assessment.

### fix(git): prune unused base trees without racing their readers

#### What changed

`foreman-reviewerd` and `foreman-diagd` now keep the newest three base trees per repository. They prune at startup and then every minute. Pruning in all daemons also removes staging entries and digest records that an interrupted build or removal left.

A base tree that a launch, a Pair config read, a review or a diagnostic job uses is pinned, and pruning never removes it. Visual refinement locks the tree that it reads, so its deletion waits.

#### Why

Every reviewed head and diagnosed commit left a full checkout under `bases/`, which grew until someone deleted it by hand. `foremand` already pruned after a pre-warm, but it could remove a tree between its build and its clone.

#### Decisions

- Pins live in the daemon's memory, because each daemon has its own bases root.
- A cancelled provision keeps its pin until the clone that it queued has finished.
- Maintenance renames what it removes to `.retired-<uuid>`, which a launch never deletes.
- A failed or contended removal is logged and tried again at the next maintenance point. It fails no launch, review or startup.

### refactor(foremand): drop the unused lane capability secret

#### What changed

`foremand` no longer accepts a capability signing secret, which only tests supplied. After a restart, an active lane still authenticates by the token digest stored in its row. Repeating `pair land --park-armed` succeeds only while the `foremand` process that parked the lane keeps running. After a restart it is refused with `forbidden`.

#### Why

The documentation promised park retries without that limit, but production never configured the secret that would have allowed them after a restart.

#### Decisions

- Park retries after a restart are not supported, by founder decision.
- The `LaneLifecycle` model drops the signing-key path. A local revocation that is not persisted now leaves the stored digest in place, so the `#1832` mutation still fails on `RevokedCapFailClosed`.

### refactor(contract): retire unported v1 features under contract 2

#### What changed

The contract now marks version 1 behaviour that was never ported as retired: the `lanes-payload`, `Status` and `Handover` results, `Plan.visual`, the command error `deferred` property, usage-limit continuation, the `run-diagnostic` registry and live `visualEvidence` hydration.

`implementer.fallbacks[].min_credits_usd`, `budget.github_defer_percent` and `visual_qa.incremental_rounds` are deprecated. Files that contain them still pass lint, and Foreman ignores them. `foreman config --explain` no longer reports `budget.github_defer_percent`.

A test now compiles every embedded contract schema, replacing a loop that discarded its results.

#### Why

The contract described behaviour that Foreman does not have, which blocked pruning the obsolete command result schemas.

#### Decisions

The contract stays at version 2. The retired command result definitions stay in their schemas until the output format version changes.

### refactor(contract): bump command results to output format 2

#### What changed

`contract/schema/command-results.schema.json` is now `urn:foreman:output:2:command-results`. It drops 179 definitions that no live command uses, including `lanes-payload`, `Status`, `Handover` and `VisualPlan`, and the optional `visual` property on plans.

The performance decision and the public part of a measure observation are now references to their own schemas instead of inline copies. A test compiles every remaining command result definition offline.

#### Why

The version 1 features these definitions described were retired in #2156. Removing them makes the schema match what Foreman emits.

#### Decisions

`command-error` stays at output format 1. Definitions still referenced by live commands stay until those commands are aligned.

### docs(pane-bridge): document dynamic hc coordinator reparenting

#### What changed

Updated the Pane bridge section of `docs/unattended.md` to document dynamic `hc` coordinator reparenting for live non-coordinator panes (implemented in #2199), including `--parent` pinning, `--hc-space` top-level fallback semantics, and empty-history replacement on move.

#### Why

`docs/unattended.md` still stated that existing panes never move when a coordinator starts or ends; bringing it into sync completes the remaining documentation item for #2185.

### feat(foremand): support PR-bound open-PR refinement and bounded resume_note

#### What changed

- `refine.brief` and `refine.apply` accept an optional `open_pr` with a PR number and head SHA. It waives the `open PR closes issue` refusal only for the issue's single open closing PR, when that PR is unarmed and at the named head. A running lane still refuses.
- A live `refine.apply` with `open_pr` reads the PR from GitHub again, and reloads the stored lanes and PRs, right before it writes the issue.
- `resume` accepts an optional `resume_note` of at most 512 bytes. `foremand` turns it into one plain line and adds it to the prompt of both reused and fresh conversations.

#### Why

The closed-loop performance cycle must refine an issue whose PR is already open, then resume its lane with the reason for the new cycle.

#### Decisions

- Requests without the new fields keep their previous wire form, so an older `foremand` still accepts them.
- `refine.refresh` and `refine.next` stay closed to issues with an open PR.
- A second closing PR that GitHub has but `foremand` has not yet synced is not seen by the recheck.

### feat(coordinatord): add guarded bounded extra-check cycle controller and inspect history

#### What changed

- One entry of `extra_required_checks` can set `perf_cycles` with `max_cycles` from 1 to 4 (default 3). `foreman-coordinatord` then reads the receipt of `M4 Perf Proof`, drafts the specification of the open PR again if the improvement is missing or too small, and resumes the lane with a note about the measurement.
- A receipt counts only for the current repository, PR, issue, case, base and head. A stale base is held once with `extra_check_stale_base`. Cycles that run out are held once with `extra_check_cycles_exhausted`.
- `inspect` lists `extra_check_cycles` with their measurements.
- A failed extra required check raises one alert instead of two. If ordinary checks failed too, the wake judge sees only those.

#### Why

A performance fix that fell short of its live measurement stopped at the founder after one attempt, although the measurement says where the time is spent.

#### Decisions

- Cycle state is one versioned `pending_work` row for each PR. There is no migration.
- The review of pull requests only classifies a proof. Work starts under the same admission guards as every other lane.
- After a draft is applied, the lane resumes in the next pass, so that pause, armed PRs and lane slots are read again.

### feat(refine): add bound interactive verifier session continuation

#### What changed

`foreman refine verifier-session bind` records the drafter and verifier handles of a refinement draft beside its brief context. `foreman refine verifier-session check` returns the bound verifier handle only while the repository, issue, body revision, commit and host still match. The coordinator now continues that verifier after a correction, and the verifier assignment says what it must check again.

#### Why

Each correction started a cold verifier that repeated the whole check. Nothing in the CLI stopped a coordinator from continuing a drafter as the verifier.

#### Decisions

- Drafter handles accumulate and survive `--reset` and a new brief, so an agent that drafted can never be bound as the verifier of that draft.
- Every brief publication drops the binding, even when its context is unchanged. `check` then reports `fresh`, as it does when nothing was bound.
- `bind` refuses a record that contradicts its brief instead of repairing it.
- Drafter reuse stays deferred.

### feat(coordinatord): reuse in-loop verifier session across corrections

#### What changed

After a correction or a repair, `foreman-coordinatord` verifies the draft in the session of the earlier verification. The verifier gets the corrected draft and its own prior findings, and still returns a complete verdict with every touch and question.

The session is reused only for the same issue revision, base commit, judge profile, harness and model. An answer counts only if the backend reports the requested session. Otherwise, or if the backend refuses to resume, the coordinator discards the answer and runs a full verification, which needs its own wake.

#### Why

Each verification after the first one read the issue and the code again from scratch.

#### Decisions

- The session is kept in memory for one refinement pass. A restart, a retry or a daily deferral verifies in full, so the stored work keeps its format and an older release can read it.
- The judge runner reports a failed resume and never retries by itself, so each model process has one reserved job.

### fix(refine): keep unresolved questions as findings in offline validation and daemon preview

#### What changed

An unresolved question in a refinement draft, under `## Open questions` or as an undecided `### Decision needed` heading, is now a finding instead of a parse error. `refine validate-draft` and the `refine apply` preview report it together with the structural, lane path, choice, coverage and lint findings. The preview returns the issue revision and records `draft_findings` or `draft_gaps` instead of `draft_malformed`.

`refine apply` still refuses to write, and `refine patch-draft` still leaves the draft file unchanged, while a question is unresolved. Drafts with malformed sections, headings or fences remain parse failures and also keep the question finding.

#### Why

One open question stopped the first preview before every other check, so the remaining defects appeared only on a later attempt and the attempt was counted as malformed.

### feat(refine): backfill live free capacity and retire closed writes in refine --next

#### What changed

`foreman refine --next` accepts `--tried`, `--written` and `--in-progress` without `--count`. It then fills the capacity that is free now, and reserves each in-progress or open written issue once. An explicit `--count` still caps the wake's total.

A running lane or an earlier tracker write no longer ends the wake. A written issue stops reserving capacity when it closes.

#### Why

A wake stopped drafting when its first lane launched. It also stayed locked to its first count after merges freed slots, and a written issue that merged and closed took a free slot again.

#### Decisions

With an explicit `--count`, closed written issues still count towards the wake's total. Only the live capacity releases them.

### feat(coordinator): enforce single-owner full-duplex event reader during refinement

#### What changed

The coordinator keeps one `foreman events` reader armed while refinement workers draft and verify. It handles an event batch or a worker completion, whichever comes first, and refills free slots with `foreman refine --next` without `--count`.

The new offline command `foreman refine pass-state` records the pending reader, the event cursor and the `in_progress`, `tried` and `written` issues in one private file. It refuses a second pending reader, a cursor that goes back, and a reservation of an issue that is in progress or written. A new pass keeps active and open written issues and frees the rest.

The coordinator fetches again only when a pinned commit is missing locally. On Codex, merge discovery still waits up to the poll interval while a worker runs, and the skill says so.

#### Why

The coordinator stopped reading events until its refinement pass ended, so merges waited minutes for the next draft. Reading during refinement needs a mechanical guard, because an event and a worker completion can both ask for the same candidate or reader.

#### Decisions

The command runs before the reader or draft starts, so a refusal prevents the duplicate. The state is local to one coordinator session, with no daemon or database change.

### fix(brokerd): raise per-UID lane connection cap to 16

#### What changed

`foreman-brokerd` now admits 16 concurrent connections per lane UID by default instead of 4. The 17th is still refused. The global cap (64), the non-lane per-UID cap (16) and the enforcement logic are unchanged.

#### Why

Live v0.337.0 telemetry recorded 260 refused connections on the primary lane account at the cap of 4, and its peak connection count could not rise above that cap.

### fix(brokerd): log expected inaccessible-repo qa_token 422s at debug level

#### What changed

`foreman-brokerd` logs a failed `broker.qa_token` request at debug level when GitHub answers HTTP 422 because the QA App cannot access the repository. The RPC error code and message are unchanged. Every other token minting failure is still logged as an error.

#### Why

`foreman-qad` asks for a QA token on repositories that do not use Visual QA and handles this refusal. The broker still logged `token minting failed` as an error each time.

#### Decisions

- The match covers only the two messages that `foreman-qad` treats as an unconfigured QA App, so permission and validation failures stay visible.
- Failures are not cached, so installing the QA App takes effect on the next request.

### fix(tests): split unclosed PEM opener prefixes in test fixtures

#### What changed

Test fixtures that open a PEM block without closing it on the same line now split the opener in source with `concat!`. Their runtime bytes are the same. A redaction test shows that a split source line stays visible while the evaluated fixture is still withheld.

#### Why

A lane that read one of these test files printed a contiguous PEM opener. The transcript redactor then withheld the rest of the lane's output.

## 0.337.0 — 2026-12-29

### feat(measure): align native reviewer workload capture and claim contract

#### What changed

`foreman-runtime` sandbox policies gain opt-in network denial, and a capture workspace nested under a denied read path stays readable with metadata access on its ancestors. `foreman-reviewerd` snapshots performance obligations from all closing issue pages, captures declared workloads on macOS under `/usr/bin/sandbox-exec` with `deny_network`, rejects empty capture output, fails closed on Linux, persists performance records on review results, supplies bounded escaped capture data only for captured obligations in the `performance-workload-data` prompt block, and publishes exact-head workload digest markers on approved `Pair review` checks across check summary and text without splitting marker lines or trusting marker-like reviewer summary lines. The end-to-end measure test covers native review publication, ticket, claim, adapter execution, observation import, stale digest refusal and tampered parameter refusal. Documentation describes the native capture boundary.

#### Why

Performance measurement claims, reviewer digests and tickets must interoperate end to end with declared consumer workloads without failing before measurement or accepting unverified digests.

#### Decisions

- Native capture is restricted to macOS `sandbox-exec` with `deny_network: true` and `node` resolved without a shell from `PATH`; Linux fails closed as `capture-failed` until Bubblewrap and a seccomp BPF filter are added.

### feat(tracker): fetch live repository catalog and fail closed on arming and lint

#### What changed

Live sync cycles and online `foreman lint` now read repository settings, active default-branch
ruleset required checks, pinned issues, issue types, milestones, and repository label definitions
from GitHub into a `RepoCatalog` cache on `DaemonCore`. Snapshot construction uses only that live
catalog; when it is absent, incomplete, or bound to another default branch, snapshots emit
fail-closed metadata and `ArmingGates`, `approval_plan`, `handle_rearm`, and `handle_lint` refuse
instead of synthesizing settings, required checks, labels, issue types, or milestones from the
repository config. `handle_lint --config` evaluates the override against the live catalog.

#### Why

Snapshots previously hardcoded auto-merge as allowed and copied required checks, merge methods,
pinned issues, issue types, and labels from the parsed config, so contract rules could not catch
missing required checks or undefined labels, and arming could authorize config-derived truth.

#### Decisions

- `RepoCatalog` is cached in memory on `DaemonCore` rather than persisted, so a daemon restart
  stays fail-closed until the first successful live sync or lint read.
- One catalog fetch per sync cycle reads repository metadata through a single paginated GraphQL
  query family and active branch rules through `GET /repos/{owner}/{repo}/rules/branches/{branch}`;
  truncated pagination, partial GraphQL errors, or missing fields mark the catalog incomplete and
  clear or replace the cached entry.
- `handle_lint` refreshes the live catalog before loading repo state and exits `2` with a plan
  error when catalog metadata is unavailable or incomplete.
- `ApprovalPlan` returns a plan error rather than `Ok(None)` when the catalog is unavailable, so an
  owed `PullFollowUp::Arm` row survives restart and recovery is owed until a live catalog arrives.

### fix(release): include unnumbered change fragments and harden build checkout

#### What changed

`scripts/release.ts` now collects every added top-level `changes/*.md` fragment (excluding `changes/README.md`) when building `CHANGELOG.md` sections and GitHub release notes, sorting numbered issue fragments numerically first and unnumbered fragments deterministically afterward by filename. The `build` job checkout in `.github/workflows/release-binaries.yml` now sets `persist-credentials: false`, while leaving the `publish` job checkout (which runs `git fetch`) intact.

#### Why

The previous `/^changes\/\d+-.+\.md$/` filter silently dropped unnumbered fragments such as `changes/multi-host-isolation.md` and `changes/sl-*.md` whenever a release also contained numbered fragments, and the native build checkout left credentials persisted unnecessarily.

### feat(measure): persist private parameters and verify claim evidence atomically

#### What changed

`foreman measure ticket` persists raw parameter file bytes under the control directory with 0700 directories and a 0600 file before inserting the ticket row, and parameter-set digests hash those raw bytes with SHA-256. `foreman measure claim` verifies the private parameter file, emits `FOREMAN_MEASURE_PARAMETERS` and `FOREMAN_MEASURE_OUTPUT` alongside the existing claim environment, and atomically rechecks the ticket, digest and candidate parameter-set freshness before spending. Live measure commands purge private evidence older than seven days, while dry runs and unpublished previews write nothing.

#### Why

Consumer measurement adapters need exact raw parameter file digests, private claim evidence paths, and single-use claims that refuse tampered or changed parameter files atomically.

### feat(measure): plumb reviewer_app_id and share workload_digest

#### What changed

`broker.ping` now exposes `reviewer_app_id` to privileged roles while lane roles keep the minimal
payload. `ControlPlaneTokenProvider`, `TrackerWriteClient`, `GitHubTrackerWriteClient`,
`GitHubGateway` and `MockTrackerClient` plumb the pinned reviewer App ID and fail closed when it is
absent or zero. Measure candidate verification reads all check runs for the head and accepts only
the latest exact-head `Pair review` run owned by that App. `workload_digest` is exported from
`foreman-contract` and re-exported by `foremand::measure`.

#### Why

Performance candidates must be gated on an exact-head `Pair review` check run issued by the pinned
reviewer App; unverified, missing-SHA or shadowed check runs must not approve them. Sharing the
CRLF-normalized workload digest calculation lets `foreman-reviewerd` reuse the contract formula.

#### Decisions

- `broker.ping` emits `reviewer_app_id` only to privileged roles and filters zero to `null`.
- `ControlPlaneTokenProvider::discover` keeps the provider available when `reviewer_app_id` is
  missing or zero, leaving fail-closed enforcement to `GitHubGateway` and measure verification.
- `MockTrackerClient::seed_pair_review` stamps the App identity only when configured, preserving
  callers that do not set one.

### fix(supervision): refuse clean-status merge without passing required checks

#### What changed

When GitHub refuses to enable auto-merge because the pull request is in a clean state, foremand now reads live check runs and combined commit statuses on the evaluated head and only falls back to a direct merge when every configured required check passes. Missing, pending, failed, unreadable, or empty required-check configuration refuses the direct merge instead of calling `mergePullRequest`.

#### Why

The clean-status fallback previously called `mergePullRequest` without verifying required CI checks on the head, so a pull request whose required checks were missing or pending could merge whenever GitHub reported it clean.

#### Decisions

`AutoMerge::Enable` carries the `merge.required_checks` evaluated by `ArmingGates` and `ApprovalPlan` instead of re-reading repository config in the fallback. Check runs are normalized with the shared `(status, conclusion)` helper also used by the snapshot wire mapping, keeping non-completed runs pending, and commit statuses use `normalize_check_state` with only GitHub's pending, success, failure, and error states accepted. Malformed paginated envelopes and malformed status entries are read errors. The check verification runs before the second authority gate so delegated authority is still checked immediately before `mergePullRequest` and is not spent when required checks are unsatisfied. Read failures return `Undecided`; unsatisfied checks and an empty required-check list return `Refused`.

### feat(workspace): prune stale base trees and snapshots after pre-warming

#### What changed

- After each base pre-warm, foremand removes the repository's oldest base trees and their Git snapshots. It keeps three, and never removes the base it just built or the one at the current default head.
- Pruning also removes Git snapshots whose base tree is already gone. Links, staging entries and names it does not know stay as they are.
- Removing a base tree now renames it aside before deleting it, so a crash cannot leave a partial tree that a later launch takes for a complete one.

#### Why

Pre-warming builds a base for every move of the default branch, so `bases_root` grew without limit.

#### Decisions

- The limit is fixed at three. The two spares serve launches still finishing on a superseded commit and give the next snapshot recent packs to reuse.
- Pruning runs only in the background pre-warm task, never during `launch` or `doctor`. A failure is logged and does not affect the pre-warm.

### fix(test): align entry_sessions host test with compact skill descriptions

#### What changed

The Claude slash-command menu check in `test/hosts/entry_sessions.py` now expects the opening words of each installed skill's frontmatter description.

#### Why

PR #1937 compacted the `/foreman` and `/foreman-coordinator` descriptions, but the check still expected the old wording, so `pnpm test:hosts` failed.

#### Decisions

The check matches the first four words because Claude wraps and truncates longer descriptions in the menu.

### fix(test): fix routed-Seatbelt test parity, Linux ETXTBSY, and webhooks_sync decoupling

#### What changed

- `lane_lifecycle` and `workspace_access` recognize an account's paths by their first component under the workspaces root, not by a `/routed/` substring.
- The fake GitHub accepts port 0, and the unit-test harness uses it. The macOS E2E suite keeps the default listener on ports 41000 to 48999.
- The scripted-lane test forwards `TMPDIR` to the process that it spawns.
- The `coordinator_label` test runs one checked-in `hc` script through a symlink and never writes an executable.
- `ApproveMergePlan` lives in the integration `harness` module, and the `lane_lifecycle` submodules name their imports.

#### Why

Routed lanes run tests under a temporary directory whose path contains `/routed/` and the packet filter keeps lanes from connecting to low loopback ports, so correct code failed there. Rewriting a script that was just executed can fail with `ETXTBSY` on Linux. The import from `webhooks_sync` and the wildcard imports made a change to `webhooks_sync.rs` alone select every `foremand` integration test.

### fix(redact): preserve cross-record PEM safety during JSONL compaction and redact lane cap

#### What changed

- Lane logs and sidecar transcripts inspect lines of up to 1 MiB. A record that does not fit 64 KiB keeps shortened tool results, or is replaced by a `record_omitted` event. The records after it stay visible.
- `thinking_tokens` ticks are no longer stored.
- `generation_end`, `capture_interrupted` and `transcript_end` report `bytes_omitted`, separately from dropped bytes. Omitted output does not make a capture `partial`.
- A line over 1 MiB, invalid UTF-8 or lost output now hides the rest of its stream. A PEM end marker no longer ends that.
- `FOREMAN_LANE_CAP` and other names that end in `_cap` are redacted as credentials.

#### Why

One long tool result hid all later output of a generation, and thinking ticks took up to half of a log.

#### Decisions

- Every line is scrubbed and checked for PEM blocks as a whole before anything is cut or left out. A line over 64 KiB that holds a PEM block is withheld.
- The line that closes a PEM block stays withheld. A PEM opening after it is found at every JSON and escape depth that the scrubber reads.
- An end record counts exactly the omissions committed before it.

### fix(supervision): eliminate phantom became_ready, auto-ack recovered notices, and harden merge settlement

#### What changed

- An issue closed by a default-branch merge no longer emits `became_ready` while GitHub has yet to close it. A newer open version of the issue, such as a reopen, emits the event. Merges into other branches hold nothing.
- When a failure recovers, its `main-ci-advisory` founder notices are acknowledged in the same transaction. Other notices stay open.
- `foreman reconcile` exits `0` when it lists only `info` and `health` notices.
- A merge webhook settles its lanes before it updates the mirror and the default branch, so a failure there no longer delays settlement.
- `foreman reconcile` without a goal reads lanes, pull requests and notices from one database snapshot.

#### Why

Merged issues woke coordinators as if they were ready to launch, recovered advisories kept `reconcile` at exit `1`, and slow mirror work left merged lanes unsettled.

#### Decisions

- A merge in the same second as the issue's last open version still holds the issue, because GitHub's times have a resolution of one second.
- A notice recorded by commit alone is acknowledged only by a main CI recovery. Release failures always carry a fingerprint.

### feat(refine): accumulate daemon preview findings, tolerate Markdown wrappers, and scaffold Bug briefs

#### What changed

- `refine --apply` reports all independent structural, visual, coverage, contradiction, amendment and lint defects in one pass. Lint warnings appear in `warnings`.
- Every `refine.apply` request that reaches a configured repository logs `foremand::refine` telemetry with `parse_failed`, also when it fails.
- Drafts can wrap labels and lane paths in `**`, `__` or backticks, put `Refinement path:` anywhere in Choices made, and use any list marker for Visual scenarios.
- Unchanged copies of read-only sections are ignored. Edited copies are refused.
- `foreman-coordinatord` reads a wrapped `Investigation:` question as an investigation.
- Refinement briefs carry the issue type, recorded choices and Done-when count, and their draft template is filled from the issue.

#### Why

Drafts needed several correction rounds because each preview stopped at its first defect and refused harmless Markdown formatting.

#### Decisions

- Apply removes the marks when it reads the draft, so the stored issue body keeps the plain labels that lint, amendment authority checks and lanes match.
- Blank template rows stay refused until the drafter fills them.

### feat(refine): add pinned-tree path verification, workflow pushability, and preflight diagnostics

#### What changed

- `refine --apply` and its dry run check `touches` and `reads` paths in the default-branch commit that becomes `lane.base`. An absent path refuses the draft as `lane-path-missing`.
- A `` New file: `<path>` `` bullet in `## Choices made` declares a `touches` file that the lane creates.
- Apply warns about anchors it cannot locate, `.github/workflows/` touches, non-empty `## Production effects`, and commands listed in the new optional `lanes.unsupported_commands`.

#### Why

A mistyped path, a workflow file that no lane can push, or a command that the sandbox blocks surfaced only after a lane had started.

#### Decisions

- Only a path proven absent refuses a draft. An unreadable tree and an unlocated anchor warn, because the symbol scanner parses only JavaScript, TypeScript and Markdown.
- New files stay in `touches`, so overlap planning still sees them.
- `lanes.unsupported_commands` is optional, so the contract stays at version 2.

### feat(refine): add offline validate-draft, pre-verifier dry-run, and draft preservation

#### What changed

- `foreman refine validate-draft` checks a draft without the daemon or GitHub, and lists the checks that only the daemon can make in `deferred_checks`. Drafters run it before they finish.
- `--brief-file` writes a private context file beside the draft. `--apply` refuses a draft that belongs to another issue, or that nobody has revised since the brief, and keeps the file. `--apply` finds the context without a flag.
- The coordinator previews a draft before it starts the verifier, and no longer deletes earlier drafts.
- The pure draft parser and checks moved from `foremand` to `foreman-contract`, so both paths run the same code.

#### Why

Drafters learned of structural errors only after a verifier had read the draft. Deleting drafts lost work that a later attempt could revise.

#### Decisions

- Path checks read the pinned commit with `git ls-tree`, because the working copy can be on another branch.
- An issue body that changes after the brief is not refused here; `--expect-revision` covers it.

### feat(refine): add bounded single-file interactive verifier patching with read-only fallback

#### What changed

- `foreman refine patch-draft` applies small edits from stdin to one draft. The launcher binds the draft, its context and the checkout through environment variables; no argument can name a path. The draft changes only when its digest matches and the edited text passes the offline checks.
- A live `foreman refine --apply` now requires `--expect-revision` as well as `--verified-sha256`. Previews need neither.
- The claude and codex verifier assignments describe the helper for a bound draft. The agy and host-neutral assignments stay read-only, and so does the unattended judge.

#### Why

A small omission that nobody disputed cost a correction and a second full verification. A live apply without a revision could also overwrite an issue edit made after the preview.

#### Decisions

- Edits replace text that occurs exactly once, so a patch cannot silently change another part of the draft.
- An edited draft with findings is not written, and the result reports the digest of the unchanged file.
- The environment binding confines the verifier only on a host that allows no other write and no environment assignments. Every other host uses the read-only path.

### fix(planner): enforce real capacity accounting in refine --next and accept bare numeric selectors

#### What changed

- `foreman refine --next` returns new drafts only within both the wake budget and the live capacity left after in-progress and written issues. At zero capacity it returns at most one design adoption and no draft, even when the caller's `--count` is stale.
- Candidates whose lanes conflict with running, admitted, written, in-progress or already selected issues are left out. Refine-ahead candidates follow the same rule.
- Issues delayed by a conflict no longer use up the `lanes.refine_ahead` budget, and neither do refine-ahead candidates that conflict or were already tried: the next one in rank is used.
- `bootstrap`, `handover` and `recovery-prompt` accept one bare issue, `2128` or `#2128`, in place of `--under` or `--issue`.

#### Why

A full repository still started a draft on every wake, and one wake could draft two issues that touch the same files. Coordinators also had to know whether a number was an Epic before scoping a session.

#### Decisions

- Backticked paths in an issue without a lane only change the order of candidates, because prose can name a file that the work does not touch.
- A refine-ahead issue that conflicts with its own armed blocker waits, because the blocker's merge would make the new lane spec stale.
- A bare issue that fails lint is refused, because `repo.state` does not report its kind.

### feat(coordinator): enable streaming launch-on-ready, bounded waits, and admission SLO logging

#### What changed

- The coordinator re-plans and launches the newly admitted batch after each live refinement write, while other drafts continue. This repository pilots `lanes.refine_ahead: 0`.
- Each event reader gets an explicit `--max-wait-secs` taken from the scoped plan and the next eligible retry. An empty expiry re-plans even when unrelated PRs are open. Refinement failures are counted per issue revision and escalated once, through a `refine:<issue>:<revision>` alert. `refine --next` passes over that revision until its body changes or the alert expires after 30 days.
- `events.subscribe` ends an idle wait, or a capability's lifetime, when either the monotonic or the wall clock reaches the deadline. The wire format is unchanged.
- `foremand` logs admission evidence under the `foremand::admission` target on each plan, bootstrap and bounded wake: `session`, `eligible_issue_revisions`, `occupied_slots`, `admitted_batch`, `in_flight_refinements`, `hold_reason` and the wait that the coordinator rules give, `recommended_wait_secs`. List fields hold JSON arrays.

#### Why

Finished drafts waited for the whole refinement batch before launch, and a sleeping Mac stopped the timer that wakes an idle coordinator. Historical events also could not separate held work from an idle coordinator.

#### Decisions

- `foreman init` keeps its `refine_ahead` default until the pilot is measured.
- A plan with an explicit `--today` is hypothetical and logs no evidence. A dated refine call leaves the in-flight drafts alone.
- A wake logs evidence for the goal last planned in that repository. It logs nothing before the first plan after a daemon start.

### fix(ingress): add GitHub quota storm shield and unified background dequeue deadline

#### What changed

- A primary or secondary GitHub rate limit now ends a catch-up sync at once, including relation hydration. The remaining requests are not sent, and stored relations stay as they were.
- The limit's reset time pauses background catch-up for every repository, whatever makes it due: staleness, a clock jump, an owed recovery or a queued retry. Queued and owed work stays and runs once the quota resets.
- Commands do not wait for startup syncs during the pause.
- Catch-up reads use background priority. Reads that a webhook or Visual QA waits for keep foreground priority.
- An unchanged default-branch head has its checks read again after five minutes, or sooner for a recovery, instead of on every sync.

#### Why

An exhausted quota made every repository repeat a full sync that could not succeed. These storms also spent the quota reserved for lanes and merges.

#### Decisions

- One pause covers all repositories, because repositories of one installation or token share a quota. With several installations, one exhausted quota also delays background catch-up for the others. Webhooks and commands are unaffected.
- The pause is held in memory. After a restart, the first sync finds the limit again.

### feat(store): add atomic per-issue relation replacement for delta sync

#### What changed

- A catch-up sync now reads sub-issues and blockers only for the open issues that changed since the last sync, or whose stored version was missing or outdated. Before, one changed issue made it read them for every open issue.
- It still reads every open issue on the first sync after a start, for a recovery, while earlier relation reads are incomplete, and when five minutes have passed since the last full read.
- The store replaces relations per issue and kind, in one transaction. An issue with no relations left on GitHub loses its own, and other open issues keep theirs.
- Every sync that stores relations also removes those that closed issues hold. Relations of other issues that point to a closed issue stay.
- An issue that opens while a sync reads relations keeps what is stored for it. Relations then count as incomplete until a full read, which follows as a recovery.
- When GitHub fails to return some relations, or cuts them short, only those stay as they were. What was read in full is stored.
- A relation written by a webhook or a command during a sync is no longer overwritten by the sync's older read. The store also refuses a read older than the last one it applied.
- `docs/commands.md` now describes how commands behave while a GitHub rate limit pauses catch-up, and which escalated issues `foreman refine --next` skips.

#### Why

One changed issue cost two requests for every open issue. A failed read for one issue also discarded what GitHub returned for all others.

#### Decisions

- The full read stays at five minutes, because GitHub may not report a changed blocker as a change to the issue.
- The order of relation writes is kept in memory for each edge. It only has to outlive a read in flight, so it needs no migration.
- The store decides which issues are open when it writes, not when the read began. The unused replacement of all relations of one kind is removed, because it deleted relations of issues that nobody had read.

### fix(pane-bridge): add dynamic coordinator reparenting and log hygiene

#### What changed

- `foreman-pane-bridge` looks every 30 seconds at the parent of each `hc` pane of a running lane, review or assessment. If the coordinator terminal above it ended, or a newer interactive coordinator for the repository started, the bridge replaces the pane with one under the current coordinator.
- Reports of missing output show their reason and size, such as `[record_omitted: oversized_record, 120 KiB, 3 times]`. Consecutive reports of the same sort show as one. A reason that Foreman does not give is left out.
- Removing an `hc` terminal that vanishes at the same moment succeeds.
- A lasting failure to read the status, the lanes or the coordinator health is logged once, and again only after it changed or ended.
- The **Lane logs** section of `docs/commands.md` describes the 1 MiB inspection limit, intentional omissions and what stays withheld after a loss.

#### Why

Herdr Desktop hides what is nested under an ended coordinator, so running lanes disappeared from view (#2185). Bursts of omitted records and a stopped daemon also flooded the panes and the log of the bridge.

#### Decisions

- `hc` sets a parent only when a terminal starts, so a move replaces the pane. The old pane stays until the follower of the new one is connected, and for good if there is no new one. Lines shown before the move stay behind. Panes of ended work do not move, because a new pane would lack their output.
- A pane never moves with `--parent`. Without a live coordinator it moves only to an explicit `--hc-space`; otherwise it stays where it is.

### feat(telemetry): add route window doctor checks, honest usage separation, and context-rot warning

#### What changed

- `foreman doctor` warns in `roles_file` about provider routes that leave `context_window_tokens`, `auto_compact_window_tokens` or `max_output_tokens` unset, and `live_occupancy` adds `usage_reporting`, `assistant_turns`, `tool_calls` and `elapsed_secs`.
- Only the top-level `type` of an oversized harness line can excuse it from a loss, and an unfinished turn no longer shows earlier totals as complete.
- `foremand` logs the harness result, scanner loss and committed park of each ended generation separately, and warns once per generation at 60 assistant turns and once at two review change requests, without acting on the lane.

#### Why

Lanes on providers that stream zero usage looked the same as lanes with no or lost usage, and routes without a window went unnoticed.

#### Decisions

The new counters stay out of the stored generation metrics, so there is no migration.

### feat(supervision): separate daemon park disposition and inline lane result schema

#### What changed

- Each lane generation has a `park_disposition`: `auto_parked`, `manual_parked` or `null`. `observability.list_generations`, `observability.lane_detail` and `foreman telemetry export` report it. A result that the lane wrote, the exit code and the exit cause keep their own values. A generation parked on request whose lane left no valid result no longer reports `failed`; its outcome is `null`, as for an automatic park.
- Launch and resume prompts, and the Pair implement and land skills, state the accepted `$FOREMAN_RESULT` fields and values.

#### Why

A parked lane usually ends with `exited(143)` and no outcome, which looked the same as a lane killed from outside. Lanes also had to guess the result values in repositories that do not carry the contract.

#### Decisions

- The park transaction records the disposition, so it survives a restart and is never inferred from an exit code. Generations parked before this change stay `null`.
- There is no migration. The store keeps the disposition as a prefix of `lane_generations.exit_cause`, removes it on read, and drops the same prefix from any cause it is given.
- Lanes still report only the five contract outcomes. A reported `parked_armed` is invalid.

### feat(lanes): enforce branch ownership preflight, launcher declaration hint, and manual park entry guard

#### What changed

- `foreman-relayd` accepts a lane's ref creation, commit or `gh pr create` only for a branch named `<type>/<issue>-<slug>` with the issue of the verified capability. `pair push` refuses other names before it calls the relay. The reviewer and Visual QA refusals name the format.
- Foreman writes `declaration_identity` to the launcher file, and `pair merge-plan` uses it when `--declaration-identity` is omitted. When there is performance evidence to judge, `foreman-reviewerd` computes the identity from the default branch.
- `foremand` parks a lane on request only if GitHub shows an open pull request of its repository and issue with auto-merge armed. A merged pull request settles the lane.

#### Why

Lanes learned that a branch name was wrong only after opening a pull request, guessed the declaration identity, and could park for a pull request that nothing would merge.

#### Decisions

- Pushes to `pr-pictures` stay allowed, because contract §7 has every lane commit its author screenshots there. A pull request cannot be opened from it.
- The declaration identity from a caller is an expectation. A different one, or an unreadable declaration, blocks with `declaration-differs`.
- The park guard applies on entry. A later disarm, a repeated request and a resume rollback leave the lane parked. `LaneLifecycle.tla` checks this with `ParkEntersArmed`, and a mutation removes the guard.

### feat(reviewerd): enforce anti-spiral lane caps, file-level oscillation, and bloat hand-back

#### What changed

- A lane can no longer start another review loop with `new_loop`. The founder still can.
- Blocking findings anywhere in one file now count as recurring. `oscillation_warning.granularity` says whether they matched by `lineage`, `hotspot` or `file`.
- A review loop that grows the PR by 600 changed lines is handed back with `stop_cause: "bloat"`. Set `bloat_hand_back_lines` to change the limit, or to `0` to turn it off.
- A hand-back for spent rounds also carries the `stop_cause` that applies.
- `review_changes_requested` events include `changed_lines`, `diff_growth` and `oscillation_warning` from reviews that the Pair reviewer App wrote.

#### Why

Review loops could keep growing a PR and fixing the same file without stopping, and the coordinator could not see it happening.

#### Decisions

- GitHub reviews carry no App ID, so `foremand` links the author's login to the reviewer App through the `Pair review` check on the same head. If it cannot, the event leaves the fields out.
- Recurrence still only warns unless `oscillation_hand_back_heads` is set.

### feat(reviewerd): promote deterministic risk floors into first-review Auto split mode

#### What changed

- Under `review_mode: "auto"`, the first whole-PR review of a loop now splits when the PR changes a path with a risk floor: `contract`, `migration`, `security_isolation`, `state_machine_lifecycle` or `ci_release_infra`. The result says `by: "risk_floor"` and names the floors.
- `auto_split_risk_floors` in `/etc/pair/reviewerd.json` turns this off. It defaults to `true`.
- The `shadow triage` log line includes `loop_id`, `selected_by` and the named `risk_floors`. It is also written when the PR could not be assessed, with `assessment_unavailable`.

#### Why

Small PRs that change a risky path got a single review, although triage already recorded their risk.

#### Decisions

- A forced mode, the mode of a stale review being retried and a `complexity:` label still win over a risk floor. A risk floor wins over the docs-only rule.
- When the list of changed paths is incomplete or cannot be read, the other `auto` rules decide.
- The setting is not part of the panel policy revision, so changing it keeps the approvals of open PRs.

### fix(visual-qa): preview companion pairing in refinement and surface screen rejection diagnostics

#### What changed

- `refine apply` refuses a draft that touches a generated acceptance companion without an associated `checks.json`, and names each touch that is not an acceptance input. It warns when a draft touches `.github/foreman.yml`, and when the default branch holds no evidence that Visual QA could assess for the draft.
- A withheld `Visual QA classification` names fixed codes, such as `missing_reference` or `unmatched_companion`, in its summary and reasons. Paths and details stay in the daemon log.
- An unchanged rejection is logged once until it recovers. Inputs that were refused are read again only after a backoff.

#### Why

A pull request could wait for hours behind `neutral: ui_paths_touched` with no cause, while the daemon logged the same historical rejection on every pass.

#### Decisions

- A companion still needs a changed associated `checks.json`. Refinement and classification share one pairing rule, and neither runs a generator.
- Only defects of pinned inputs are held between retries. Authority and the exact-head Pair review are read on every pass.
- A draft that touches only `.github/foreman.yml` gets a warning, because a refusal would make policy issues impossible to refine.

### feat(workspace): add async base snapshot pre-warming and per-stage provisioning timings

#### What changed

- When a repository's default branch moves, foremand builds the base that the next launch needs in the background: the mirror commit, the sealed base tree, the Git snapshot and the lane read grants. Syncs, catch-ups, push webhooks and merge webhooks all trigger it.
- The `lane batch launch finished` log line now reports `git_refresh_ms`, `acl_repair_ms`, `clone_ms`, `mode_restore_ms` and `git_setup_ms`, with `base_cache_hit`, `snapshot_cache_hit` and `acl_cache_hit`. A `base pre-warm finished` line reports the background build.

#### Why

The first launch after a merge built the base tree while the operator waited. The timings show which stage to improve next.

#### Decisions

- One worker builds one repository at a time. Moves that arrive during a build collapse into one build of the latest head.
- A failed build is logged and changes nothing else. The launch builds the base itself, as before.

### fix(test): gate ProvisionStages import on macOS in workspace_access.rs

#### What changed

The `workspace_access` integration test imports `ProvisionStages` only on macOS.

#### Why

Only the macOS snapshot fixture uses the type, so Linux Clippy rejected the import as unused.

### feat(sandbox): harden lane env/cache parity and single-sudo doctor probe

#### What changed

- Every lane starts with `ZDOTDIR=/var/empty` and a UTF-8 `LC_ALL` default, and without `BASH_ENV`, `ENV` or `PROMPT_COMMAND`. `FOREMAN_SEATBELT_ACTIVE=1` is set only when the Seatbelt write-fence wraps the lane.
- `caches_root` now also holds `GOPATH`, `GOLANGCI_LINT_CACHE`, `XDG_CACHE_HOME`, `npm_config_cache` and `PLAYWRIGHT_BROWSERS_PATH`. None of them is added to `PATH`.
- `foreman doctor` has a `lane_environment` check. It covers `~/.zshenv`, the locale, cache access, a live `sandbox-exec` run, a write-fence without `caches_root`, and the PF anchor. It uses the one `sudo` call per account that doctor already made.
- `foreman-brokerd` logs each new peak of simultaneous connections per UID, and refusals at the per-UID cap.

#### Why

A lane account's `~/.zshenv` leaked variables into lane shells. Go, lint, npm and Playwright caches failed with `EPERM` inside the write-fence, and doctor did not show the cause.

#### Decisions

- The lane connection cap stays at 4 until the logged peaks show real contention.
- Playwright browsers must be installed once into each account's cache directory.
- Doctor cannot read the PF rules when the anchor has its usual mode `0600`, so it names the `pfctl` command instead of using root.

### chore(ci): add routed-Seatbelt CI parity gate and incremental monolith test extraction

#### What changed

- `ci.yml` has a `routed-parity` job. It runs path-sensitive `foremand` integration tests and the macOS E2E loopback tests with `TMPDIR` in a `routed/.test` directory. `check` fails if the job fails.
- Five tests that read through the real GitHub delta client moved unchanged from `webhooks_sync.rs` to `github_delta_reads.rs`. The helpers that both files use moved to `harness.rs`.
- `foreman-file` advises against blocking more than 8 disjoint leaves behind one Epic or a blanket chain.

#### Why

Tests that passed in CI failed in lanes of the routed account, whose temporary directory contains `routed/`. Any edit to the largest `foremand` test file selected all of its tests. Blanket blockers kept independent leaves from starting.

#### Decisions

- The job is skipped when no relevant path changed, so `check` accepts a skipped result and no other result except success.
- The job sets the path but applies no Seatbelt profile. The `rust` job runs the live Seatbelt tests.
- The extracted tests are a module of the existing integration target, so no second test binary is linked.

### feat(telemetry): add 0023_refine_attempts migration and foreman activity --slo

#### What changed

- `foremand` stores the outcome, failure code and stage latencies of every `refine --apply` attempt, also of dry runs, refusals and errors, for 90 days. `observability.list_refine_attempts` lists them.
- `foreman telemetry export` writes them as `refine_attempt` records.
- `foreman activity --slo` reports the share of eligible time without a running lane, the delay of admitted launches behind another refinement, and how refinement attempts ended.

#### Why

Refinement churn and idle capacity could only be estimated from events, which do not say whether work was eligible.

#### Decisions

- Time without valid admission evidence is reported as unknown. It is in no numerator or denominator, and an unknown ratio is `null`, not `0`.
- An admission record is valid for at most 31 minutes, because `events --wait-batch` waits up to 30.
- Records hold closed codes, numbers and IDs only. The export leaves out the hash of the issue body.

## 0.336.0 — 2026-12-28

### fix(relay): remove markPullRequestReadyForReview from lane GraphQL allowlist

#### What changed

`foreman-relayd` no longer allowlists the GraphQL `markPullRequestReadyForReview` mutation. Any lane request carrying it fails closed with `disallowed_operation` before fetching a lane token or forwarding to GitHub.

#### Why

The relay already enforces per-issue PR ownership for `relay.gh pr ready`, but the GraphQL allowlist let any lane bypass that guard by naming another pull request's node ID directly. No lane caller uses this mutation through `relay.graphql`; lanes mark their own issue's PR ready through the ownership-checked `relay.gh pr ready` path and founder-side `foremand` calls the mutation directly.

#### Decisions

Remove the unused mutation from the relay allowlist instead of adding GraphQL ownership lookups, so every target (cross-issue, issue 0, or unresolvable) is refused with no extra GitHub round trip.

### test(broker): replace is_op_allowed oracle with static authorization matrix

#### What changed

- Added an exhaustive static `expected_op_allowed` table in `crates/foreman-brokerd/tests/broker_isolation.rs` and made `enforces_full_peercred_caller_authorization_matrix` assert every `(PeerRole, BrokerOp)` cell against it instead of production `is_op_allowed`.
- Added a companion test comparing production `is_op_allowed` with the static table across every peer role and operation.

#### Why

The authorization matrix test previously used the production policy as its own oracle, so an accidental privilege grant in `is_op_allowed` would pass the test silently.

## 0.335.0 — 2026-12-28

- feat(coordinatord): add extra\_required\_checks gate and head-bound check-failure wakes (#2173) ([0559984](https://github.com/vulcancodehq/foreman/commit/05599843269b0908d4abc4b173a4ecd973f0bbd9)).

## 0.334.1 — 2026-12-28

- fix(isolation): sever macOS TCC inheritance and block lane TCC probes (#2127) ([194f619](https://github.com/vulcancodehq/foreman/commit/194f6194cd0cacb0dc7ccab4dbabfa5953ab5ddf)).

## 0.334.0 — 2026-12-28

- feat(foremand): classify routed Claude provider exhaustion on terminal result errors (#2126) ([4dc3901](https://github.com/vulcancodehq/foreman/commit/4dc39018db48a9cef7180b1d291a5447f0f75268)).
- feat(cli): add provider checks to doctor, provider telemetry export, and host docs (#2125) ([afc8deb](https://github.com/vulcancodehq/foreman/commit/afc8deb885272fcd816ae2a37deadba402599669)).
- feat(foremand): unify first-class provider implementer routing and Pair launcher separation (#2124) ([ab9fac3](https://github.com/vulcancodehq/foreman/commit/ab9fac35068bbd41ab319e8dfcdbf1a81a8a5ca8)).
- feat(roles): support named provider routes in roles.json, helper, and CLI schemas (#2123) ([e2c1e48](https://github.com/vulcancodehq/foreman/commit/e2c1e48dd0c89bcaeb692ed8e645d9acaa01e682)).
- feat(foremand): add generic provider routing, scoped exhaustion, and generation provider persistence (#2122) ([953743e](https://github.com/vulcancodehq/foreman/commit/953743ea273ce161439f829130615a9539970e13)).
- feat(foremand): enforce multi-provider required-credential boundary in lane-exec (#2121) ([eb84d08](https://github.com/vulcancodehq/foreman/commit/eb84d08694bc3f2312f26d45f6d3ae11c0e00876)).
- feat(contract): add provider registry and generic Claude fallback wiring (#2120) ([6e26b6f](https://github.com/vulcancodehq/foreman/commit/6e26b6fb44349985083e807e534d658aef563f3c)).

## 0.333.0 — 2026-12-28

- feat(coordinatord): persist transient refine retries and add same-account fallback judge (#2119) ([4f7904c](https://github.com/vulcancodehq/foreman/commit/4f7904c8ef9e05203e53460668d2ae33f9f1dbeb)).
- feat(release): dispatch viewer sync when promotion gate is bypassed (#2117) ([044029d](https://github.com/vulcancodehq/foreman/commit/044029d3c91eadf5ffb3cbd28ab8d0b801bec2ab)).
- feat(coordinatord): route questions and structural preview before verifier (#2118) ([6a29ed7](https://github.com/vulcancodehq/foreman/commit/6a29ed74cf32d590f3d687700b6e051d5272fe22)).

## 0.332.1 — 2026-12-27

- fix(coordinatord): do not relaunch after hand\_back on unchanged revision and flush alerts between judges (#2116) ([3fcce26](https://github.com/vulcancodehq/foreman/commit/3fcce266b90b9692a62389d794f92f1433c74a74)).

## 0.332.0 — 2026-12-27

### feat(ci): scope pre-push Rust tests to impacted crates and changed targets

#### What changed

- Added `scripts/rust-test-selection.ts` and `scripts/test-rust-changed.ts` (`pnpm test:rust:changed [<base>] [--dry-run]`), computing affected Rust crates via `cargo metadata --locked --format-version=1` reverse-dependency closure and narrowing leaf integration test-only edits to their affected test targets/modules while failing closed to `--workspace` on workspace manifests, toolchain pins, shared fixtures, or unmapped `crates/` paths.
- Wired `scripts/test-rust-changed.ts` and `scripts/rust-test-selection.ts` into `scripts/test-selection.ts` inventory triggers and added table-driven unit tests in `test/rust-test-selection.test.ts`.
- Updated `AGENTS.md`, `docs/development.md`, and `docs/testing.md` so Rust pre-push checks keep workspace-wide static checks (`cargo metadata`, `cargo fmt --check`, `cargo clippy --workspace --all-targets`, `check-rust-invariants.ts`) on every push while using `pnpm test:rust:changed` (with `<last pushed head>` on review fixes) and keeping `main` CI's full `cargo test --locked --workspace` unchanged.

#### Why

Running `cargo test --locked --workspace` across all 26 crates on every incremental review-fix push adds 2+ minutes of build-slot contention even for leaf test-only edits, whereas Node checks already scope pre-push tests with `pnpm test:changed` and rely on `main` CI for full-suite gating.

#### Decisions

- Keep workspace-wide `pnpm verify:formal:drift`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `node scripts/check-rust-invariants.ts` on every Rust push so cross-crate compilation, formal drift, and invariant regressions are still caught locally before push.
- Narrow directory-rooted integration test modules (`tests/<target>/<mod>.rs`) only when `mod <mod>;` is declared in the target root, the file is a non-deleted `.rs` file, and neither the target root nor any sibling references `<mod>` or uses a wildcard `super::*`/`crate::*` import; otherwise fail closed to the full integration test target or package.

### fix(ci): preserve workspace-unified Cargo features in scoped Rust pre-push tests

#### What changed

- Updated `scripts/rust-test-selection.ts` to read non-default workspace-unified features from `cargo metadata --locked --format-version=1` (`resolve.nodes[].features`, excluding `"default"`) and emit `--features <pkg>/<feat>,...` on scoped package and integration-test `cargo test` commands.
- Moved CLI-only `cargo metadata` shape validation (`isCargoMetadata`) into `scripts/test-rust-changed.ts` so `scripts/rust-test-selection.ts` stays within the 400-line Oxlint limit with zero warnings.
- Extended `test/rust-test-selection.test.ts` to verify workspace-unified feature preservation across package-scoped, target-scoped, module-filtered, and deleted-test selections.

#### Why

Under `cargo test --locked --workspace`, Cargo unifies non-default features across workspace members (including `foreman-ipc/async-server`, `foreman-protocol/async-io`, `foreman-runtime/async-runtime`, `foremand/test-support`, and `foreman-bench/soak`). Running scoped `cargo test -p <pkg>` without those features silently skipped feature-gated tests such as the 9 `#[cfg(feature = "async-server")]` tests in `crates/foreman-ipc/tests/ipc_integration.rs`.

#### Decisions

- Derive enabled non-default features directly from `cargo metadata`'s workspace resolve graph instead of hardcoding per-crate feature flags so new workspace-unified features are picked up automatically.

## 0.331.0 — 2026-12-27

### fix(pane-bridge): defer unparented hc panes, format agy transcripts, and quiet cancelled reviews

#### What changed

- `foreman-pane-bridge` no longer attaches `herdr.space` or opens orphan `hc` terminals for non-coordinator agents (lanes, designers, code reviews, and QA assessments) when no `--parent`, live `foreman_coordinator=<repo>` terminal, mirrored coordinator pane, or explicit `--hc-space` is available. Live agents wait and nest automatically if a coordinator appears; ended agents dismiss immediately.
- `foreman-protocol` formats Antigravity (`agy`) JSONL `init`, `step_update`, `result`, and `error` records into compact styled lines alongside Claude and Codex.
- Cancelled and stale review jobs map to `done` (short done retention) instead of `error` (24-hour alert retention).

#### Why

Standalone `pair review` runs outside a Foreman coordinator were spawning unnamed numbered top-level tabs (`4`, `5`, `6`) in Herdr Desktop spaces, printing raw truncated Antigravity JSON, and lingering for 24 hours with a `Needs you` badge when cancelled.

#### Decisions

- Only `AgentRole::Coordinator` auto-discovers a Herdr Desktop space; non-coordinator panes require a live coordinator parent or explicit `--parent` / `--hc-space`.
- `PaneBackend::create` returns `Created::Opened(Target)` or `Created::Deferred` so waiting for a coordinator never logs warnings, leaks Unix sockets, or triggers exponential backoff.
- Antigravity transcript formatting lives in `foreman_protocol::transcript::format_agent_record` so both local `foreman-pane-bridge` and `vps-observe` render `agy` output identically.

## 0.330.0 — 2026-12-27

### fix(release): exclude superseded held prereleases from active holds

#### What changed

`pnpm release:status` and `pnpm release:cut --watch` no longer list or select a held prerelease that is older than `latest`. `pnpm release:retry` refuses one, with or without its tag. `pnpm release:status <tag>` still reports it.

#### Why

An abandoned prerelease is immutable and stays a prerelease on GitHub, so every later report warned about it, and a retry could verify an old release again.

#### Decisions

A `latest` release whose own candidate record is still `held_prerelease` supersedes nothing, so a manual edit cannot hide older holds. Without a tag, `release:status` also skips candidate records older than `latest`, so a `latest` release without a record is selected over an abandoned one.

## 0.329.0 — 2026-12-26

### feat(release): speed up startup config sync, TTY watch, and held-release retries

#### What changed

- `SyncEngine::run_pass` in `crates/foremand/src/ingress/sync.rs` now fetches the default branch and `.github/foreman.yml` before paginating repository issues, populating `repo.config_yaml` promptly after daemon startup or upgrade.
- `pnpm release:status --watch` and `pnpm release:cut --watch` now update in-place via ANSI escape codes when stdout is a TTY (with live ticking durations), keep append-only output for non-TTY logs and `--json`, report job-level durations for `release` and `publish` when available, and print the retry command when a release ends up `held`.
- Added `pnpm release:retry [tag] [--dry-run] [--watch]` (`scripts/retry-release.ts`) to reauthorize a held prerelease via `release-binaries.yml` (`reauthorize_only=true`) and track the new verification run without rebuilding native binaries.
- Lowered the default mirror CI/release poll interval in `scripts/mirror-ci.ts` from 15s to 5s.

#### Why

- After a post-upgrade `foremand` restart against a large repository, running `foreman config <repo> --explain` could race full issue pagination (~20s) and fail with `ConfigExplainStatus::Missing`.
- Watching a release repeated the entire status block on every state change, displayed the outer 15-minute `release.yml` wrapper time on the `release` stage, and lacked a single-command way to retry verification on a held prerelease.

#### Decisions

- Kept `findRelease` full-page scanning unchanged to preserve draft discovery and duplicate-tag refusal invariants.
- Modeled `afterRequestId` / `afterBinariesRunId` in `release-pipeline.ts` so `pnpm release:retry --watch` waits through the renewal workflow instead of immediately exiting on the superseded failed verification run.

### ci(release): cancel superseded CI runs and cache public release builds

#### What changed

- A newer `ci.yml` run on `main` cancels the active one instead of waiting for it.
- `build-binaries.yml` runs only from `workflow_dispatch` on the public `main`, checks out the release tag, and keeps a Rust cache per target.
- `sync-release` finds its run by workflow, event, branch and tag title. It records the run commit as `mirror_run_head_sha`, and `download-release` checks it with `--expected-run-sha`.
- `pnpm release:status` finds an unrecorded build by its tag title on `main`, then by tag branch for older releases.

#### Why

Superseded runs delayed the result of the newest commit. Builds that ran on a tag could not read the cache of an earlier release, so each release compiled every crate again.

#### Decisions

- The run commit is read from the discovered run, not before the dispatch, because a CI sync can move the public `main` between the two.
- `queue: max` is removed from `ci.yml` because GitHub refuses it together with `cancel-in-progress: true`.
- `mirror_run_head_sha` is optional in release records, so existing records stay valid.

## 0.328.0 — 2026-12-26

- fix(review): fail closed on partial split failure and verify merge-plan evidence parity (#2077) ([5642213](https://github.com/vulcancodehq/foreman/commit/56422131c97711f52f7912077cbbd552fa710bee)).
- feat(telemetry): capture lane occupancy, compaction, token billing and route metadata (#2076) ([10843a4](https://github.com/vulcancodehq/foreman/commit/10843a438bdde0789cbb1cd847fe75042d97b3bf)).
- fix(coordinatord): accept draft blocks without refreshed\_at and keep bare mirror synced for judge (#2075) ([6af6ad6](https://github.com/vulcancodehq/foreman/commit/6af6ad6ba26457238b68c4a132a376aab004aad4)).
- fix(vps-observe): use founder control socket path inside prospector-foreman (#2074) ([07f77e0](https://github.com/vulcancodehq/foreman/commit/07f77e0ff9aaa129416ec70c977c3af27c0d703f)).
- feat(observability): mirror reviewer and QA jobs and live coordinator judge state (#2073) ([24b58f6](https://github.com/vulcancodehq/foreman/commit/24b58f619db19506e5551e2995ce44cea6a2b178)).
- fix(upgrade): install foreman-pane-bridge in native upgrade (#2072) ([77720b0](https://github.com/vulcancodehq/foreman/commit/77720b0d67f3d372be409f19c58666003bf2fa26)).
- feat(coordinator): add zero-Tokio foreman-pane-bridge for hc and herdr visibility (#2071) ([60e17ca](https://github.com/vulcancodehq/foreman/commit/60e17ca224ee27dbad48920841d943e3638adcd4)).
- fix(vps-observe): eliminate macOS /bin/sh trap race in signal and silent-stream tests (#2070) ([1e86f01](https://github.com/vulcancodehq/foreman/commit/1e86f0183594952b99fa0e8e1e6c3a7b2e20c46f)).
- feat(vps-observe): add zero-Tokio read-only host and guest observation helper (#2069) ([d46daf6](https://github.com/vulcancodehq/foreman/commit/d46daf6ebd9661b273893e7c1b10b31fc1caf589)).

## 0.327.0 — 2026-12-26

- fix(packaging): refresh third-party notices inventory for foreman-coordinatord (#2068) ([344a528](https://github.com/vulcancodehq/foreman/commit/344a52884461635c712bf6f8718da3780472ec76)).
- feat(coordinator): add unprivileged foreman-judge and foreman-coordinatord headless supervisor (#2067) ([0c9852c](https://github.com/vulcancodehq/foreman/commit/0c9852cd2915424117b23553b7a3dd220350b0c0)).
- test: purge low-value tests and speed up the slowest ones (#2065) ([f3260bb](https://github.com/vulcancodehq/foreman/commit/f3260bbf8b59db06f532c3d82a131acf64d78a95)).
- feat(security): add fail-closed PR-only merge guard, unarmed hand-back, and backend-only QA switch (#2066) ([9ffe8da](https://github.com/vulcancodehq/foreman/commit/9ffe8daea958470110b2ed674e294cb4c3fc3b27)).

## 0.326.1 — 2026-12-25

- fix(tests): eliminate visual\_qa\_wakes boot wake race and relayd gh\_exec ETXTBSY flake (#2061) ([ef8fd01](https://github.com/vulcancodehq/foreman/commit/ef8fd0152cd65602d5ad9d442adce6a177fe26b0)).
- fix(pair): clarify that pair push returns a new remote oid distinct from local HEAD (#2059) ([f1104d2](https://github.com/vulcancodehq/foreman/commit/f1104d247c05134f827fd5159c84554f0c7cb90b)).
- perf(git,doctor): compare snapshot packed-refs in-process and check caches and worktrees for Spotlight (#2058) ([77ced15](https://github.com/vulcancodehq/foreman/commit/77ced157bc555d56053b9bcb197109a0cf27d612)).
- fix(pair): clarify pair push lane binding flags and attempt mismatch error (#2057) ([2d38718](https://github.com/vulcancodehq/foreman/commit/2d387180abb02d40b1f9069a36d7ea7323ae2d59)).

## 0.326.0 — 2026-12-25

### feat(qa): add bounded retention and pruning for Visual QA baselines

#### What changed

After each successful pull request assessment, `foreman-qad` prunes that repository's superseded Visual QA baselines. For each screen and viewport it keeps a base commit's baseline while it is among the 8 most recently used and was used within the last 30 days. It always keeps the current default-branch head and the base commits of running assessments. Serving a cached baseline now refreshes its `created_at`.

#### Why

Every new base commit added a PNG and a `qa_baselines` row for each screen and viewport, and nothing removed them.

#### Decisions

Pruning removes files first, through directories opened without following symlinks, then deletes their rows in one transaction. A failed removal keeps the rows for the next pass. A row written or served since the pass read it is kept. If GitHub cannot name the default-branch head, the pass deletes nothing. Pruning failures are logged and never change an assessment's result.

### docs(contract): align --route exhaustion text and pair config show README

#### What changed

Contract §2 now states that an explicit `--route` stays subject to exhaustion checks, and says how harness, `primary`, named fallback and designer routes behave when exhausted. The Claude host README describes `implementer_harnesses` and the nullable `roles.implementer` in `pair config show --json`.

#### Why

Both passages disagreed with the implementer roles behavior shipped in #1914. This corrects the descriptions only; runtime behavior, schemas and the contract version are unchanged.

### fix(contract): align goal closure verification rules with epic gate

#### What changed

Goal closure reviews accept a `production:` link to a verification Task that carries the `foreman-verification` marker, with or without `needs: human`. They refuse a link to an issue closed as not planned, whichever form it uses, and the reason names the item.

#### Why

A finished goal stayed owed until someone added `needs: human` to its verification Task by hand, and an abandoned verification issue counted as verified.

#### Decisions

Goal and Epic closure reviews share one check. The Epic rules are the reference. An issue with neither the marker nor the label stays refused in both.

### feat(coordinator): refine from subagent results without rereading drafts

#### What changed

- The verifier returns each disputed point with evidence and a proposed ruling, and lists the scope, authority and founder points separately. A `pass` carries the SHA-256 of the draft it verified.
- A live `foreman refine --apply` requires that digest as `--verified-sha256` and refuses a missing or different one as `draft-unverified`, before any GitHub write. A dry run accepts a draft without a digest but refuses one that does not match.
- A corrected draft goes to a fresh verifier before live apply.
- `pnpm measure:coordinator` recognises a refinement pass when `refine --next` is piped, filtered, or run in a subshell, and reports a cost for each refined issue.

#### Why

The coordinator reopened briefs, drafts and source to rule on disputes, to write corrections, and to trust corrected drafts. That reading made up about half of the context cost of a refinement pass.

#### Decisions

- The gate binds verification to the exact draft bytes and needs no stored state. It does not identify who computed the digest.
- The digest stays optional on a dry run because small disputes are previewed before correction.
- The verifier needs a shell to compute the digest. Without one, live apply fails closed.

### fix(supervision): announce failed releases and report accurate lane and replay events

#### What changed

- foremand finds the release jobs of a repository that declares no `release` checks, as contract §2 describes. A failed release on the default branch now emits `release_changed` there too.
- A failed `release_changed` carries its `incident`. The checks in health and release incidents carry `run`, `job` and `url` when GitHub provides them.
- A lane that exits 0 with no pull request and no readable result is reported as `failed`, not `completed`.
- The event schema lists the `lane_exited` outcomes that foremand emits, and the contract example uses one of them.
- An event that cannot be read during replay logs a warning with its sequence number. The events after it still arrive.

#### Why

A release job failed after `check` had passed and nobody was told, because foremand never looked for release jobs in workflows. Lane and replay events also hid what had happened.

#### Decisions

- A sync reads the workflows only when the default-branch head or the configuration has changed. If the read fails, foremand keeps the release checks it found before and tries again.
- A detected release stays advisory: it does not stop ordinary launches.
- After the upgrade, a failed release still in the five-commit window is announced once.
- Stored events and commits without the new fields stay readable.

### feat(supervision): explain Visual QA and PR-check holds and default results

#### What changed

- A pull request head that waits for an unreachable `foreman-qad` or `foreman-diagd`, or for an answer that `foremand` does not know, gets one `visual_qa_held` or `pr_check_held` per reason. Retries and restarts add none. Reports about an earlier head or a closed pull request are ignored.
- The last failed Visual QA attempt for a head sends one `visual_qa_held` saying that no further attempt will start.
- `acceptance_gate_held` waits until `Pair review` has finished and no Visual QA retry is due.
- `visual_default_result` carries the scenarios, run and blocking reason from `foreman-qad`, with at most eight findings across all scenarios. It is sent even if the GitHub check was announced first.

#### Why

An outage or the end of the retries was visible only in the `foremand` log, gates that only waited for review looked like work, and a failed default-branch run did not say what it found.

#### Decisions

- Announced holds and gates that still wait are part of the saved watch state of the repository, so no migration is needed.
- The first failed call announces the outage. The reason text stays the same however the fault shows.
- `findings` and `findings_omitted` are optional, so older events and an older `foreman-qad` stay readable.

### fix(git): reclaim read-only shared replay workspaces without EACCES

#### What changed

`WorkspaceReaper` moves read-only (`0o555`) workspace directories into trash and removes them in the background. When the kernel refuses the move with `EACCES`, the reaper adds owner write to the workspace root through a pinned, no-follow, same-device directory descriptor and retries the rename once. If the retry fails, it restores the original mode.

#### Why

Moving a directory to a different parent requires write permission on the directory itself. Every finished shared replay checkout in `foreman-diagd` therefore stayed on disk until a daemon restart swept its parent directory.

#### Decisions

The adjustment lives in the shared rename path, so every reaper caller gets it and shared replay checkouts stay read-only while leased. It touches only the workspace root, which keeps the exit path O(1); the background removal already handles read-only descendants. Workspaces that are already writable incur no extra system calls.

### perf(lanes): eliminate per-lane git fetch during APFS workspace checkout

#### What changed

On macOS, `foremand` keeps a read-only Git directory beside each base tree that restricted lanes use, at `<bases_root>/bases/<owner>/<repo>/<sha>.git`. It holds a detached `HEAD` and an index at the base commit, and the mirror's branches as `refs/remotes/origin/*`. Each restricted lane copies it with APFS copy-on-write instead of fetching from the mirror.

Before each launch `foremand` checks the directory against the mirror and sends the lane its digest. The lane copies the directory and uses the copy only if it has the same digest. Otherwise the lane fetches from the mirror as before. A lane also fetches when its workspace is on a different volume.

#### Why

The local `git fetch` took most of the time needed to create a lane workspace. With this repository's mirror, preparing one lane fell from 971 ms to 169 ms, and four lanes from 1,737 ms to 298 ms (medians, one local account, without `sudo`).

#### Decisions

The digest accepts only the files that `foremand` creates, so an unexpected file, link or loose ref makes the lane fetch. It covers pack files by name and size, because hashing their contents would slow launches of large repositories.

`foremand` prepares the directory when it launches restricted lanes, so existing base trees need no migration and the review and diagnostic sidecars do no extra work. It records the digest beside the directory when it builds it, in `<sha>.git.digest`. Before each launch it replaces the directory if the digest or the mirror's branches differ. The replacement reuses only the pack files of the repository's newest unchanged directory, so it fetches only new objects. `foremand` keeps the four newest directories of each repository.

### feat(ci): add manual secure release dispatch workflow and CLI

#### What changed

A push to `main` now only validates. The new `release.yml` workflow runs only on `workflow_dispatch` and cuts the signed release, native binaries and candidate verification. `pnpm release:cut [sha]` checks the commit, shows the planned release and dispatches the workflow. `--dry-run` shows the plan without dispatching.

#### Why

Every merge to `main` built a release and ran the hosted macOS sandbox verification, even when several commits were meant to ship together. The founder now chooses when to spend those minutes.

#### Decisions

- `release.yml` repeats the CLI's checks before it configures signing, so a dispatch from the GitHub UI cannot release a commit without a passing `ci.yml` run on `main`.
- Only the `origin/main` tip can be released. If publication fails after the release commit is pushed, run `ci.yml` on that commit and dispatch `release.yml` for it.
- Release state records accept `release.yml` and still accept `ci.yml`, which wrote the existing records.

## 0.325.1 — 2026-12-24

- fix(ci): eliminate macos-e2e and lane\_lifecycle test flakes (#2034) ([037f953](https://github.com/vulcancodehq/foreman/commit/037f953f9c3a6fbb6a2f879695b739b4fb61c125)).

## 0.325.0 — 2026-12-24

### feat(observability): add unified foreman logs, local debug-bundle, and metadata-only telemetry export

#### What changed

- `foreman logs review` and `foreman logs qa` show the transcript of one review job or Visual QA assessment, by ID, issue or pull request. They can narrow it by round, reviewer or scenario.
- `foreman debug-bundle` collects the lane logs, reviews, assessments and transcripts of an attempt, issue or pull request in a new private directory. It scrubs all text again, stays within `--max-bytes` and lists in `manifest.json` what is missing.
- `foreman telemetry export` writes one JSON line per lane generation, review job and assessment, newest first. Every value is a number, a validated ID or a word from a fixed list, apart from the repository name, which `--scrub-repo-names` replaces.
- The commands accept only a daemon that runs under the expected account, and hold one page of each listing or transcript at a time.

#### Why

The daemons already recorded this history, but reading it took hand-written socket requests. Comparing models on another host needs data that cannot carry private text.

#### Decisions

- Without `--tail`, `logs review` and `logs qa` show the whole transcript, as `logs lane` does.
- The sidecar sockets and UIDs use the variables that `pair` already reads, such as `PAIR_REVIEWER_SOCKET`, so an installation is described once.
- An export goes on only without a daemon that is not installed or not running. Any other failure ends it, because an unattended export would otherwise lose a whole kind of record unnoticed.
- A bundle also goes on without a daemon that refuses or times out, because it is meant for examining a broken one. Neither command goes on when a daemon runs under an unexpected account.
- `--out` accepts no links in its path, apart from those of the system itself, so private data cannot end up elsewhere.
- A bundle writes transcripts last and lane logs at the very end, because they are the largest and would otherwise use up the limit.
- A bundle never infers which attempt a review belongs to. It reports `exact`, `ambiguous` or `unknown` from the IDs in the records.
- An unknown state, scope or verdict is exported as `other`, like an unknown error code, so that it differs from a missing one.
- Secondary reviewers are exported as numbers derived from their IDs. The export then has to remember no IDs, and a reviewer has the same number in every export. Someone who guesses an ID can confirm it.

## 0.324.0 — 2026-12-24

### feat(observability): add scrubbed sidecar transcripts, pre-capture QA summaries, and founder read RPCs

#### What changed

- `foreman-reviewerd` keeps the scrubbed output of each review and discussion job in one transcript of up to 16 MiB. Split reviewers, the verifier and retried discussions share it. The job also records its harness, model, effort, phase times and how complete the transcript is.
- `foreman-qad` records every `qa.assess` call and its screens before it captures anything, and updates each screen when its worker ends. A failed capture, a failed model run or a cancelled call stays in the history after a retry. Its transcripts hold capture summaries and model output, up to 4 MiB per call.
- The founder reads both through `reviewer.list_jobs`, `reviewer.transcript`, `qa.list_assessments`, `qa.assessment_detail` and `qa.transcript`. Lanes get `forbidden`, and so does any caller on `qa-lane.sock`.
- `reviewer.review`, `reviewer.discuss` and `qa.assess` accept `corr_issue` and `corr_attempt_id` from the founder. `foremand` sends them with an assessment when exactly one lane worked on the pull request.
- Each minute, the sidecars remove transcripts that are older than 14 days or exceed 1 GiB in total. They remove assessments and review phase times after 90 days.

#### Why

Both daemons parsed the output of their models and then dropped it, and a QA run that failed early left no trace. Finding out why a review was slow or a capture failed needed `sudo` access to the service accounts.

#### Decisions

- Output is transcribed when a process ends. Following a running process would need changes to the shared subprocess runner.
- A cancelled job reports its transcript as `partial` or `unavailable`, never as complete, because the runner discards the output of a process that it stops.
- An unterminated last line is dropped unless it is a complete JSON document, because a reader that stopped early looks the same as the end of the output.
- An interrupted assessment has no end time, so its retention counts from its start.
- Transcript records about how a step ended hold codes and exit statuses, not error texts. Error texts can quote output that the scrubber discarded. Callers still get them.
- A known secret that spans several lines is hidden line by line. If hiding a secret would break a JSON line, for example because it is a number, the whole line is hidden. This also applies to lane logs.
- If `foreman-qad` does not know the lane hint, `foremand` sends the assessment again without it. Any other refusal is final. Without this, a `foreman-qad` that an interrupted upgrade left behind would never assess that head.

## 0.323.1 — 2026-12-24

- fix(webhook): keep distinct pending arm heads in UnrecordedArms (#2030) ([66a6e43](https://github.com/vulcancodehq/foreman/commit/66a6e438e684cd9861c404a3db9aa19ef0c0d33b)).

## 0.323.0 — 2026-12-24

### feat(observability): persist scrubbed lane JSONL logs, durable generations, and foreman logs lane

#### What changed

- `foremand` stores the output of every lane attempt in `~/Library/Logs/foreman/lanes/<attempt UUID>.jsonl`, scrubbed before it is written. A log holds at most 32 MiB.
- Each run of a lane process is now a durable generation with its role, route, account, harness, model, effort, timings, result and log state. A lane also records where its last start failed.
- `foreman logs lane`, `foreman logs design` and `foreman logs daemon` show these logs and the daemon logs, with `--follow`, `--tail`, `--raw` and `--json`. They need no `sudo`.
- The founder socket serves `observability.list_generations` and `observability.lane_detail`. The lane socket refuses both.
- Logs are removed 14 days after the attempt last ran, or earlier, oldest first, while they exceed 2 GiB together. Generation details are deleted after 90 days.
- Design lanes start as `designer` sessions instead of `implementer` ones.
- The relay also redacts the plain base64 form of its GitHub token.

#### Why

`foremand` dropped lane output as soon as it had found the thread ID, and kept no history of the runs of an attempt. A slow or failed lane could only be diagnosed by hand on the file system.

#### Decisions

- A generation is allocated in the transaction that activates the lane. A start that fails before that leaves no generation, and its stage is recorded instead.
- Each generation has its own writer thread behind a bounded queue. When the disk stalls, log records are dropped and counted, and the lane is not delayed.
- After lost or unreadable output, Foreman withholds the rest of that stream until a PEM end marker, because the lost part could have opened a key block.
- A process that ends while `foremand` is not running has no recorded end time or duration.
- `bytes_captured` and `bytes_dropped` both count raw output bytes, so together they are the total output.

## 0.322.1 — 2026-12-24

### perf(lanes): consolidate launch sudo calls into workspace-op prepare-launch and prepare-batch

#### What changed

- A restricted launch or resume uses two `sudo` calls instead of four. One lane command, `workspace-op prepare-launch` or `prepare-resume`, prepares the workspace, the private tmpdir and the launcher file and checks the model credentials. The other call spawns the lane.
- A batch prepares all its lanes of one account with a single `workspace-op prepare-batch`, so `N` lanes use `1 + N` calls instead of `4N`. It works on up to 16 lanes at a time, and a lane that fails removes only the files created for it.
- A checkout starts two fewer `git` processes. Foreman writes the temporary `safe.directory` file and the `origin` remote itself.
- `foremand` logs `prep_ms`, `spawn_ms` and `total_ms` for each launch batch, measured from admission to the last activation.

#### Why

Each restricted lane paid for four `sudo` starts and seven or eight `git` starts before its harness ran, which grew with every lane in a batch.

#### Decisions

- The sudoers rule is unchanged. The request travels on stdin, so launcher contents never appear in the arguments or in errors.
- A batch still fails as a whole: when any lane fails, Foreman rolls back its siblings.
- `foremand` accepts only paths that it asked for in the reply, because the reply comes from the lane account. If a reply is missing or unusable, a launch reclaims its own workspace and tmpdirs, unless every reply for that lane says that the workspace already existed. A resume reclaims only tmpdirs and never touches the workspace.
- The request names three possible tmpdirs, so a name that is already in use does not cost another `sudo` call.
- `prepare-batch` raises its own soft limit on open files. `launchd` gives the daemon 256, which 16 concurrent checkouts can exceed.
- The earlier `provision`, `resume` and `private` operations stay, because a running daemon can call a newly installed binary until it restarts.

### fix(tests): remove four live sources of flakiness on main

#### What changed

- The `foreman-ipc` unit tests that assert a dropped listener refuses connections hold the test spawn guard from before they bind until they finish. Production `unix_stream_socket` no longer takes a test-only lock.
- Before a lane child execs on macOS, it marks every descriptor above stderr close-on-exec.
- `CatchupCoordinator::tick` and the background catch-up loop queue the due repositories and start them while they hold the catch-up state lock. One reading of host pressure decides both. The prune of old webhook deliveries and the reads that decide what is due happen before that step.
- `foreman-test-support` exports `HANG_GUARD`, two minutes. The configured PR check, timed alert and Visual QA wake tests use it for every wait that ends as soon as its condition holds, and `wait_for_check_history` polls through `wait_until_async` instead of spinning on `yield_now`.
- `test_daemon_config` sets the host pressure poll to an hour, as it already does for the sync and revocation retry loops.

#### Why

Stress runs of the Rust suites under parallel load found four causes of failure that earlier fixes had not removed.

`privilege::rundir::tests::flat_socket_removal_respects_locks_live_listeners_and_file_types` still failed on macOS after #2006: 15 of 400 local runs and four `check` runs on `main`. A child spawned by another test thread holds a copy of every open descriptor until it execs, so a listener that was already bound stayed reachable for a moment after the test dropped it. #2006 excluded spawns only while the socket was created. With the guard held for the listener's lifetime, 800 runs pass.

macOS has no `pipe2` or `SOCK_CLOEXEC`, so the standard library sets `FD_CLOEXEC` in a second system call. A child forked by another thread in that window keeps the descriptor after exec. A long-lived lane that inherits another spawn's pipe keeps it open until the lane exits, and that spawn, or the read of that child's output, blocks for the lane's lifetime. With the test lane `exec sleep 60` this is the 60-second stall behind the `foreman-e2e` and `broker_relay_e2e` failures on the macOS runners. A standalone reproduction stalled 17 times in 84,689 spawns, each for exactly the lifetime of the long-lived child, and never in 96,471 spawns once that child closed what it inherited. The same window can hand a lane a daemon socket. Lanes launched through `sudo` were already covered, because `sudo` closes inherited descriptors.

`tick` queued the due repositories, awaited the prune, and then started the queue. The background catch-up loop shares that queue and starts whatever it finds each time it runs. On a loaded host its first run could fall in the prune, so the background loop ran the sync and the tick reported no repository. Every test built on `CatchupRig` failed this way at its first tick, in 3 of 28 loaded runs of the `foremand` integration suite.

The configured PR check tests wrapped their whole body in a 10, 12 or 30 second deadline and each history wait in a 5 second one. `configured_pr_check_publication_is_issuer_bound_and_retries_without_rerunning` takes 1.9 seconds alone and exceeded its 12 seconds in 36 of 36 runs with six copies of the suite in parallel. #1823 had raised a sibling test from 12 to 30 seconds after it failed on `main`. A test daemon also polled the real host pressure every five seconds, so a change on the runner emitted an event that no test expected.

#### Decisions

- The `foreman-ipc` guard stays a `#[cfg(test)]` read-write lock: listener tests share it, and the three macOS test commands take it exclusively across `spawn`.
- The lane child bounds its scan with `proc_pidinfo(PROC_PIDLISTFDS)` and no buffer, which reports the size of the descriptor table in one system call. `RLIMIT_NOFILE` is not a usable bound: it is 1,048,576 on a developer shell. A lock around every spawn would also close the window, but each spawn site in the daemon and in the tests would have to take it. Linux sets the flag atomically and is unchanged.
- Moving the prune ahead of the queueing would have closed the catch-up gap only on a single-threaded runtime. One lock scope closes it on both. A repository that a tick queued but could not start at once can still be started by the background loop.
- A deadline in these tests only stops a hung test, so it is one constant that exceeds a loaded run, not an estimate per test.
- Test daemons that inject no probe still sample the host once at start. With the native probe forced to report critical pressure, the `foremand` unit and integration tests passed, so the remaining builders were left alone.

## 0.322.0 — 2026-12-23

### feat(security): enforce per-lane HMAC capability auth on qad qa-lane.sock

#### What changed

- `foreman-qad` requires a valid `FOREMAN_LANE_CAP` when a lane calls `qa.status`, `qa.gate` or `qa.publish`. A lane reaches only the pull requests of its own issue. `qa.status` answers for the last head that the daemon confirmed; `qa.gate` and `qa.publish` check the live head on GitHub before they write. `qa.ping` and founder calls need no capability.
- `pair status-qa`, `pair qa-gate` and `pair qa-publish` send `FOREMAN_LANE_CAP` when it is set, except with `--founder`. Founder calls, including `pair qa-assess`, also drop a `capability` found in the `--input` file.
- `pair wait` removes the capability from the message of a `stale_pr` refusal, as it does for every other error.

#### Why

Lanes share an operating system account, so the peer UID alone let one lane read the Visual QA status of another lane's pull request, publish reviews on it or update its gate check.

#### Decisions

- `foreman-qad` uses the verifier in `foreman-ipc` that `foreman-relayd` and `foreman-reviewerd` use, and accepts the same token.
- The daemon verifies the capability before it parses the rest of the request, and confirms the pull request before it reads its store, checks or reviews.
- If a head moves without the daemon noticing, `qa.status` can still answer for the old one, because it only reads. `qa.gate` then gets `forbidden`, and `qa.publish` gets `qa_error` from the publisher's own check. Neither writes anything, and later lane calls for the old head get `forbidden`.
- When the QA App is not configured for the repository, a lane with a valid capability still gets that answer from `qa.status`. The daemon then has no token to look up the pull request, and the answer contains nothing from GitHub or its store.

## 0.321.0 — 2026-12-23

### feat(security): enforce reviewerd lane HMAC capabilities and persist lane token hashes

#### What changed

- `foreman-reviewerd` requires a valid `FOREMAN_LANE_CAP` on every operation that a lane calls, except `reviewer.ping`. A lane reaches only the pull requests and review jobs of its own issue. Founder calls need no capability.
- `pair` sends `FOREMAN_LANE_CAP` with reviewer operations when it is set.
- Review jobs record the issue, attempt and account of the lane that started them.
- `foremand` stores the SHA-256 digest and expiry of each live lane's token, so lanes that outlive a daemon restart keep their access to the lane socket. The digest is cleared when the lane or its capability ends.
- `foreman-brokerd` lets the reviewer and QA accounts read the capability key and revocations.

#### Why

Lanes share an operating system account, so the peer UID alone let one lane read, answer or cancel the review of another. A `foremand` restart also locked out every running lane, because the minted tokens were known only in memory.

#### Decisions

- `foreman-relayd` and `foreman-reviewerd` share one fail-closed verifier in `foreman-ipc`, behind `async-server`.
- `foreman-reviewerd` accepts the token that `foremand` already mints with the `relay` audience. Kernel peer credentials keep one sidecar from replaying it to another.
- A resumed attempt keeps access to the reviews of its issue. A job without a recorded origin is matched by the branch of its pull request.
- A lane launched before this release has no stored digest and stays locked out of the lane socket after a restart, as before, until it is resumed.

## 0.320.1 — 2026-12-23

### fix(ipc): serialize macOS test socket binds against child spawns

#### What changed

Added a `#[cfg(test)]` `RwLock` guard in `foreman-ipc` so unit tests that create Unix listening sockets (`UnixListener::bind`, `unix_stream_socket`) hold a shared read lock while macOS unit tests spawning child processes (`/bin/chmod`, `/bin/ls`, `/usr/bin/sandbox-exec`) hold an exclusive write lock across `.spawn()`. Updated the covered helper source digests (`foreman-roles-helper`, `foreman-rundir-helper`).

#### Why

macOS XNU lacks `SOCK_CLOEXEC`, so socket creation and `fcntl(FD_CLOEXEC)` are two syscalls. Concurrent test process spawns could inherit a listening Unix socket FD during that window and keep the socket accepting connections after `drop(listener)`, causing `privilege::rundir::tests::flat_socket_removal_*` to flake in macOS CI.

#### Decisions

Scoped the lock strictly to `#[cfg(test)]` and released the write lock immediately after `.spawn()` (before waiting on the child) so production code paths are unchanged and tests remain fast and deterministic without sleeps or retries.

## 0.320.0 — 2026-12-23

### fix(sync): bound catch-up staleness and recover unfinished work

#### What changed

- A repository gets a full catch-up sync at least every 10 minutes, however many webhooks arrive. Syncs now run at `warn` host pressure and pause only at `critical`.
- A webhook delivery or sync that fails, is interrupted, or cannot read a PR's files or checks makes `foremand` sync the repository again after 15 seconds, then on a backoff of up to 5 minutes.
- That recovery, and the first sync after a restart, also settle the lanes of merged PRs and recheck open PRs for conflicts, even when GitHub reports no change.
- A push to the default branch applies a changed `.github/foreman.yml` at once. If the file was deleted, the old configuration stops applying.
- Up to four repositories sync at once, and a slow one no longer holds up the others, including at startup.
- Each sync logs what it found that no webhook had reported, by kind.

#### Why

Any webhook postponed the sweep, so a busy repository could go without a full sync indefinitely. Any elevated host pressure stopped sweeps completely. A delivery that failed after storing its row was never finished, because later syncs saw no change.

#### Decisions

- The 10-minute limit takes effect at 585 seconds, because waiting for one more 15-second tick could pass it.
- A failure that arrives during a sync is not settled by that sync.
- A `404` for `.github/foreman.yml` removes only a configuration that was read from GitHub, and only once the default branch is known to exist. Any other failed read keeps it.
- If the default branch moves while conflict checks run, their results are dropped and the repository owes a recovery.
- A repository without a mirror owes no recovery for the conflict checks it cannot run. A commit missing from an existing mirror does.
- Conflict checks use the stored base branch of a PR that the daemon has not seen since it started, so a restart does not check a PR for another branch against the default branch.
- A PR file list with an incomplete entry, and a commit-status read that GitHub denies, count as failed reads. A denied status read used to be skipped, so a sync now fails until the App has the `statuses` read permission that `docs/setup.md` asks for. A file list that reaches GitHub's 3,000-file limit is not a failure, because reading it again cannot complete it.

### feat(supervision): update repository state at once after lane and founder changes

#### What changed

foremand now works out what is ready, what can be refined and which PRs need attention again as soon as one of these happens:

- a lane starts, parks, resumes or exits
- a launch or a resume fails and is rolled back
- `verify`, or a `tracker.*`, `refine.*` or `measure.*` command that writes, ends, even if it failed part-way

A dry run or a read-only command does not trigger this. The webhooks GitHub sends for the same changes add no second event.

After `authority grant`, `update`, `revoke`, `role set` or `role clear`, foremand runs Visual QA again for every open PR the grant or role covers. For an organization role, that is every registered repository of the organization.

foremand also checks authority again right before each step that relies on it: writing a delegated Visual QA classification, asking for the check that passes on it, switching auto-merge on, and merging a PR that is already clean. A grant that was revoked or has expired in the meantime does none of these. If it ends after the classification was written, foremand withdraws the classification first, so that it does not stand even if Visual QA cannot be reached, and the check does not pass.

#### Why

When a lane exited, nothing worked out what had become ready, so that waited for the next webhook or the catch-up sync. Founder commands waited in the same way when GitHub's webhook was lost. A PR could also be armed on a revoked grant until Visual QA next looked at it.

#### Decisions

- The wake is raised where a lane event is stored, not from the event broadcast. The broadcast drops messages when a receiver falls behind, and it also carries the events this work produces.
- A rolled-back resume stores no event, so it raises its own wake.
- A grant or role cannot move to another repository or organization, so its scope after a change also covers what it covered before.
- Before arming, foremand asks whether some grant or role covers the PR now, not whether it is the one named in the published check. Otherwise any unrelated authority change would block PRs covered by a role.
- If GitHub's file comparison cannot be read before arming, the PR is not armed. Before, that failed read skipped the acceptance check.
- A command that will change an issue now first stores the version it reads from GitHub, in one step with the blockers and sub-issues that came with it. Otherwise an issue that got `needs: human` or a blocker on GitHub could be announced as ready because of an older or missing stored copy. A version that is not stored leaves none of its blockers or sub-issues behind.
- If foremand's copy is newer, or differs with the same time, the command reads GitHub again, up to three reads in all. If GitHub still returns an older version, the command ends with `conflict` and changes nothing on GitHub for that issue. Otherwise it could be checked against an old body and overwrite a newer one.
- A body, type or label change that GitHub confirmed is now stored even if the command then fails, for example because the issue could not be read back. This covers `tracker.*` and `refine.apply`. A label change is only added to the copy foremand held before it, and never over a newer one.
- A PR that loses its authority while it is being armed is not retried. A new grant runs Visual QA again, and that can arm it.
- When `rearm` merges a PR that is already clean, `pr_merged` still comes with the merge webhook, which carries the merge commit. Check runs published by `measure` commands also still arrive by webhook.

### feat(upgrade): restart non-root sidecars over IPC and skip unchanged root helpers

#### What changed

- Each sidecar accepts a founder-only restart operation (`broker.restart`, `relay.restart`, `reviewer.restart`, `qa.restart` on `qa-founder.sock`, `diag.restart`). It acknowledges the request, drains and exits so that `launchd` starts the new binary.
- On macOS, `foreman upgrade` restarts sidecars with unchanged plists over their sockets. It waits for a new process each time, and for a new broker `generation` before it replaces another sidecar's plist or restarts anything else. It uses `sudo launchctl` only for a sidecar that cannot restart itself.
- `roles-helper` and `rundir-helper` print a digest of their covered sources for `--source-digest`. The upgrade replaces a helper only when that digest differs or the installed file fails a trust check. `scripts/check-rust-invariants.ts` fails when a digest is stale or a new helper source is untracked.
- `foreman upgrade --dry-run` lists the steps that need `sudo` and why, in `sudo_prompts` with `--json`. `target_assets_inspected` is `false` when the target release's templates and helpers are only checked after download.

#### Why

Every release asked for several `sudo` passwords even when nothing privileged had changed. A prompt now means that a plist, a root helper or a protected directory really needs root.

#### Decisions

- The upgrade reads `restart_supported` from a ping before it asks for a restart. `foreman-relayd` up to 0.319.0 answers an unknown founder operation with `forbidden`, which must otherwise fail the upgrade.
- If the broker is not ready or does not come back, the other sidecars keep their plists, and they and `foremand` keep running as they are.
- A sidecar that `launchd` reloads must answer on its default socket before its step succeeds, also with a locally edited plist, unless that plist names another socket.
- A plist kept because of a broker failure is not remembered. If its template changed in that release, the next run prints the commands that update it.
- A release helper without a digest is compared byte for byte, so rolling back to 0.319.0 or earlier still works.
- Sidecars get 75 seconds to come back, longer than the 55-second drain limit of `foreman-diagd`.

## 0.319.0 — 2026-12-23

### fix(visual-qa): retry external read failures and bound default-branch lookup

#### What changed

- A Visual QA pass that cannot read a pull request's changed files or evidence is retried. Until a retry succeeds, it publishes no `Visual QA classification` and leaves a passing `Visual QA` check in place.
- A failed or refused assessment of a default-branch commit is retried when its backoff ends, for that same commit. The charging rule and backoffs are the ones pull requests use.
- The search for the pull request behind a default-branch commit stops after GitHub has answered three times that there is none. A later merge webhook for that commit restarts it. A failed or incomplete answer is retried and does not count.
- `foreman-qad` reports an exhausted GitHub quota as `rate_limited`, with the time at which it resets. `foremand` waits until then and does not count the attempt as a failure. The watch feed shows the assessment as held, not failed.

#### Why

A failed read was treated as "nothing there", so the pass succeeded with the wrong answer and nothing retried it. Nothing woke up for a default-branch retry, and a commit with no pull request behind it was looked up again every 60 seconds without limit.

#### Decisions

- Each default-branch commit has one wake key, `DefaultQa { repo, sha }`, and its own lock. The state stays in memory, so after a restart only the branch's current commit is picked up again.
- A default-branch commit keeps the deadline of its last failed pass. An earlier wake, a push or a sync waits for it, so nothing runs before a quota resets. A merge webhook restarts the search only while the pull request is still unknown, and never before a quota reset.
- `foremand` keeps every default-branch commit that still owes a retry, and the last 256 settled ones. Settled history never cancels a retry or resets its attempt count.
- `null` for a file or directory is GitHub's answer that it does not exist. An answer that lacks a requested part, or contradicts what GitHub reported for the same commit, is a failed read. For example, a directory that its parent lists cannot be missing, and neither can a file that the comparison says was added or changed, nor a scenario directory that encloses it. A search counts as answered only when every listed pull request can be ruled out and there is no further page.
- An automatic pass on a pull request that turns out to touch UI paths is now withdrawn after its evidence has been read, not before.
- Evidence that is itself invalid or over the limits is not a failed read. A pull request still gets the `unknown` classification. A default-branch commit is settled with a warning, where it used to be read again on every sync.
- A file list that GitHub cut short, such as one for a very large pull request, still withdraws an automatic pass.

### fix(ingress): emit PR and pressure events atomically with recorded changes

#### What changed

foremand now stores each of these six events in the same SQLite transaction as the pull request change it describes: `pr_head_changed`, `pr_base_changed`, `pr_conflict_detected`, `check_failed`, `checks_passed` and `review_changes_requested`. If the write fails or foremand stops, neither is stored, and the change is announced once when it is processed again.

That transaction also records the work the change requires: waking a parked lane, or arming an approved pull request. foremand clears the record when the work is done. What is still owed after a restart is settled once the repository's first sync attempt ends. A closed pull request, a problem that is gone, or a deliberate disarm cancels it.

If waking a lane or arming fails, the webhook or sync that caused it still succeeds, because the work stays recorded.

`host_pressure_changed` events that could not be written are kept and sent in order by a later poll, even if the pressure has changed back since.

#### Why

The event was written after the change, in a second transaction, and nothing recorded the work that was still owed. If foremand stopped in between, or the second write failed, the change looked already handled. The event, the lane wake or the arming was then lost for good.

#### Decisions

- The owed work is kept in the existing `repo_watch_state` table, in one row per repository with the key `follow-ups:<owner>/<repo>`. There is no migration. It is separate from the watch baseline because a repository that has not finished its first sync has no baseline, and creating one early would end its silent start.
- The same row keeps the name of each open pull request's base branch. The name used to be held only in memory, so a base change first seen by a sync after a restart was not announced.
- Arming that fails before GitHub decides, for example because the reviewer sidecar is down or the pull request cannot be read, stays owed until the repository's next catch-up. When GitHub refuses the arming itself, that is final, as before.
- A lane that admission declines to resume is not tried again, as before. A lane whose resume fails on storage or execution stays owed.
- The record of an owed wake lists the lanes already settled. A queued resume notice or an automatic resume commits together with that entry, so an interrupted wake never announces or resumes a lane twice, even if the lane is parked again.
- Every piece of owed work gets its own number, which is never reused. Finishing one can therefore not clear the same kind of work owed later, such as arming the next head.
- When arming parks a lane, the same transaction clears the arming owed for that pull request, so a lane resumed by hand afterwards is not parked again. A lane that parks itself leaves it owed.
- Unwritten pressure events are kept in memory until they are written, without a limit. They are lost if foremand stops first.
- The lane lifecycle model gains an invariant for owed arming and a mutation that reproduces the failure.

### feat(supervision): run sidecar LaunchDaemons non-root with per-sidecar socket and private log directories

#### What changed

- `launchd` starts `brokerd`, `relayd`, `reviewerd`, `qad` and `diagd` directly as their service accounts through `UserName`, with a `ThrottleInterval` of 2 seconds.
- Default sidecar sockets move to `/var/run/foreman/{broker,relay,reviewer,qa,diag}/` and logs to `/var/log/foreman/{brokerd,relayd,reviewerd,qad,diagd}/`. Explicit socket flags, environment variables and config values still apply.
- A sidecar started without root binds its sockets only as the `--run-as` account, in a directory which that account owns and nobody else can write to.
- `foreman upgrade` provisions the directories before it replaces a sidecar plist, including on hosts without a managed lane directory. If they are not ready, or a sidecar's service account does not exist, it neither replaces nor restarts the sidecar and fails the step. After the move, the root helper removes unused flat sockets and locks.
- `foreman doctor` adds `sidecar_launchd`, which warns about a sidecar plist that is untrusted, lacks the right `UserName` or logs outside its private directory, including through a link.

#### Why

The sidecars started as root from binaries that the founder can write, and lane accounts could read their logs.

#### Decisions

- The rundir helper accepts a request without `--lane-dir`, so a flat lane socket no longer prevents the sidecar directories from being created.
- Hosts on 0.318.0 or earlier run `foreman upgrade --skip-services`, then `foreman upgrade`. The first command runs the old upgrade code, which would replace the plists before the directories exist, so it must leave services alone.
- The upgrade recognizes the exact 0.318.0 sidecar templates in addition to the previous release's, because the skipped refresh has already replaced the installed copy. It matches no other old version.
- A sidecar started as root still requires a root-owned socket directory and refuses the provisioned ones. Binding as root in a directory that the service account controls would let that account race the ownership change.

## 0.318.0 — 2026-12-23

### fix(health): announce default-branch health and release results once

#### What changed

- `foremand` no longer repeats a health or release result when its commit drops out of the five recent commits and comes back, also after a restart.
- A sync keeps the pushes and check results that webhooks recorded while it was reading GitHub. Before, it replaced them with its older copy.
- `release_changed` reports a passing release only when it ends an earlier release failure, once for each failure. While a newer release is unfinished or failed, an older one that passes, also by a rerun, ends nothing.
- When a rerun turns a failed commit green, `foremand` announces the recovery once. If a newer commit has already ended that failure, the rerun announces nothing. Contract §2 now says this.
- A pass ends only the failures it proves: every check that failed must now report `SUCCESS` from the same issuer. A skipped check proves nothing. The failure stays open for a later pass, and is not announced again if the commit fails once more before then. A rerun that leaves its own failure open also ends no older one.

#### Why

On 21 December `foremand` announced the same commit as passed twice, 52 minutes apart. It forgot a result as soon as the commit left the list of recent commits, and a sync that finished late could put the old list back. It also announced every passing release, although contract §2 asks for one only when it ends a failure.

#### Decisions

- The founder decided on 2026-12-22 that a rerun which turns a failed commit green is announced, because it tells the coordinator that `main` is healthy again.
- `foremand` remembers the results of the last 100 commits it has seen on the default branch, and which checks failed. They stay in the watch state it already saves, so there is no migration.
- The store tracks in memory what webhooks write while a sync reads GitHub. Those checks win over the fetched ones, even if they went back to an earlier value.
- If a push arrives during the read and GitHub's list has a different head, the list alone cannot show which is newer. `foremand` keeps the pushed order and reads GitHub again, up to three times in total.
- State saved by an older release has only a fingerprint of the checks that failed. The first sync after the upgrade finds them in the commits stored with that state, before it replaces those commits. If they are not there, later polls are searched whenever they show a new check. A recovery that the older release had announced is not repeated. A pass saved by that release counts only once its commit is in the list and passes again. Until then `foremand` neither hides a recovery nor forgets that the pass may have announced it.
- A commit that fails again after its failure had ended and a rerun had turned it green counts as a new failure and is announced again.
- `recovered` names the fingerprint announced with the failure, even if more checks failed on that commit later. A rerun that turns a commit green names that commit's own failure, not an older one.

#### Known limits

- During the upgrade, the commit that had ended a failure may show no result, because it is being rerun or is out of the list. If another pass ends the failure first, that recovery is announced a second time.
- After the upgrade, a failure stays open without a recovery if its commit is no longer stored with the failed checks, more than 13 checks are reported, and a middle-sized part of them had failed. Small and nearly complete sets are found.
- If GitHub itself answers a sync with an older list, and no push arrived meanwhile, `foremand` stores it, because it cannot tell this from a branch that was reset. The next sync corrects the list, and no result is repeated.
- If a release failure leaves the five recent commits before a release proves its recovery, no recovery is announced.

### feat(supervision): provision sidecar socket and private log directories via root rundir helper

#### What changed

A new root-owned helper, `/usr/local/libexec/foreman/rundir-helper`, provisions `/var/run/foreman`, the founder's lane socket directory, a socket directory for each installed sidecar account and a private log directory for each under `/var/log/foreman`. On macOS, the founder can read the private logs through an ACL and lane accounts cannot.

`foreman upgrade` installs and refreshes the helper, runs it when a directory needs repair and points `com.vulcancodehq.foreman.rundir.plist` at it. `foreman doctor` has a new `rundir` check for the helper and the directories.

#### Why

The boot job ran the founder-writable `foreman` binary as root, so any process running as the founder could gain root at the next boot. The new directories let a later release run the sidecars without root and keep their logs from lane accounts.

#### Decisions

- The helper checks every existing directory before it changes any. It refuses symlinks, unexpected owners and directories that others can write to through the mode or a macOS ACL, instead of repairing them.
- Trusted directory chains in `foreman-ipc` now refuse an ACL that lets anyone except root or the expected owner change a directory. Read-only and deny entries are still accepted. This applies to every caller.
- Root helpers and the boot plist must belong to `root:wheel` and carry no ACL. `foreman upgrade` replaces one that does not, including the roles helper, and removes any copied or inherited ACL before it publishes a root-owned file.
- The boot plist and directories change only after the helper matches the release. The plist is migrated before the directories, so an unsafe directory cannot keep the old root job in place.
- If no lane directory needs the old boot job, `foreman upgrade` removes it. It leaves the job in place and reports a failure when it cannot determine the lane socket, or when the plist was edited or is not in a trusted directory.
- The helper, `upgrade` and `doctor` share one directory layout and argument format in `foreman-ipc`.
- Lane directories cannot use the sidecar directory names `broker`, `relay`, `reviewer`, `qa` and `diag`, in any letter case.
- `foreman __foreman-install-release ensure-rundir` keeps working for boot plists that have not been migrated. It now refuses unsafe directories too.
- A missing helper or directory is a `doctor` warning, so the upgrade that first ships this check still succeeds. `--strict` fails on it.
- The upgrade that first ships the helper still runs the previous version's installer. Run `foreman upgrade` once more to install the helper and migrate the boot plist.

## 0.317.4 — 2026-12-22

### fix(supervision): queue capability revocation atomically when parking a lane

#### What changed

- `foremand` records a lane as parked and queues the revocation of its capability in one SQLite transaction. If `foremand` stops or crashes straight after that, it finishes the revocation when it next starts.
- Committing a parked lane wakes the revocation worker, even if the task that parked the lane is cancelled while the commit is running. The worker keeps trying until `foreman-brokerd` confirms or the capability expires.
- If a running lane holds no port lease, for example because the port pool changed, `foremand` stops its process before recording the lane as parked. If that stop fails, the lane is not parked.
- At startup, `foremand` sends queued revocations before it recovers lanes. A recovery error that stops startup no longer delays them.

#### Why

Parking committed the lane's new state first and revoked its capability afterwards. If `foremand` stopped in between, the lane stayed parked with a working relay capability, and nothing recorded which capability to revoke.

#### Decisions

- The queue is the existing `pending_revocations` table, so there is no migration. Every transition to `parked_armed` queues the lane's capability, including one that restores a parked lane after a failed resume. Revoking a capability twice is harmless.
- `foremand` does not revoke before it records the lane as parked. Lanes could then not park while `foreman-brokerd` is down.
- Before it reads the queue, the worker waits for the writes already sent to SQLite. It therefore also sees a parking commit whose caller was cancelled.
- For a lane with a port lease, stopping the process needed no change. The parking transaction already records the process with its port, and `foremand` stops it after a restart. A process without a port lease cannot be recorded that way, so it is stopped first.
- A lane whose process `foremand` stopped this way stays parked. The exit does not count as a failed one.
- Parking runs in its own task, which `foremand` waits for when it shuts down. If the caller is cancelled halfway, the lane still ends up fully parked.
- The `verify-lane-lifecycle` model has a new invariant and a mutation that reproduces the failure.

### fix(ingress): prevent stale issue webhooks from undoing newer state

#### What changed

- An issue or comment webhook older than the stored issue changes nothing. Its delivery reports `stale_out_of_order_issue_event`.
- A sync that was already reading issues when a newer change arrived no longer overwrites that change.
- After a founder command changes an issue, GitHub's webhooks for that change never undo it, even when several changes share one second.
- `deleted` and `transferred` webhooks always close the stored issue, whatever their time.

#### Why

`foremand` stored whichever version of an issue arrived last. Two webhooks that finished out of order, or a command that wrote an issue twice, could briefly bring back an old label or state. Founder commands also stored the local clock, so their rows could not be compared with GitHub's times.

#### Decisions

- One rule covers webhooks, sync and founder commands: an issue's `updated_at` holds only GitHub's time, and an older version never replaces a newer one. A webhook without a time never replaces a dated issue.
- GitHub's times have one-second resolution. When two versions differ but share a time, `foremand` reads the issue from GitHub. It applies the answer only if nothing wrote its own copy meanwhile, not even a webhook that repeated the same content. Otherwise it compares again, up to three times. If the read fails, returns an older version or keeps being overtaken, the delivery or sync fails and can be retried.
- `foremand` counts the writes to each issue in memory to notice those changes. Nothing new is stored in SQLite.
- A reply from GitHub that lacks a field `foremand` stores is an error, so it cannot blank a stored issue. Only an empty answer, or one about another issue, counts as a missing issue. The reply to an edit may omit the body, type or milestone, as GitHub's API allows. `foremand` then reads the issue, and the edit counts only if that read is at least as recent.
- If GitHub no longer has an issue that is already stored as closed, a late webhook or sync for it is skipped.
- Commands that edit or close an issue store the whole issue from GitHub's reply, or from the read that checks the body if that is newer. A change someone else made during the command is therefore kept, and later steps of the command see it.
- GitHub returns no time for label changes, so `foremand` reads the issue after each one. That is one more request per label change.
- A command reports success only if the issue `foremand` then holds shows the change. This covers bodies, labels, types, milestones, closing an issue and adopting a design.
- A command removes `needs: decision` or `needs: human` only while the issue still has the body its checks passed on. If someone overwrites the body earlier in the command, the gate stays. If that happens during the removal itself, the command reports a failed or partial result. `refine` stops its label changes in the same way.
- If a comparison with GitHub fails after part of a command has succeeded, the command still reports which steps were done.
- If GitHub's reply to an edit, or the read after a label change, has no valid time, the command reports an error instead of success. A new issue is stored with time 0 instead, because an error would lose its number.
- The plain issue upserts are now available only to tests, so production code cannot skip the comparison.

#### Known limits

- If an older version of `foremand` stored an issue with a local time later than GitHub's, updates before that time are skipped. The next change on GitHub after that time corrects the issue.

## 0.317.3 — 2026-12-22

### fix(webhook): finish in-flight webhook deliveries after client disconnect

#### What changed

- `foremand` finishes a webhook delivery even if GitHub closes the connection first, for example after its 10-second limit. The delivery counts as processed.
- A delivery that shutdown interrupts, or that panics, is no longer left recorded as received. Redelivering it from GitHub processes it instead of answering `duplicate`. A delivery that was already processed stays recorded, even if a duplicate of it is interrupted.
- `foremand` answers 503 `too_many_deliveries_in_flight` when it is already processing as many deliveries as it accepts connections (`max_rpc_connections`). It does not record the refused delivery, so it can be sent again.
- A delivery that shutdown interrupts gets 503 `webhook_interrupted` if its sender is still connected, and so does one that arrives after that point. One that panics gets 500 `webhook_processing_failed`. These used to close the connection without a reply.

#### Why

The HTTP request owned the work, so a sender that disconnected cancelled it halfway. The event was not applied, its row stayed, and a manual redelivery was answered `duplicate`.

#### Decisions

- Each verified delivery runs in its own task from before its first database call. The request only waits for the result.
- A delivery owns the row it inserts until it succeeds. The row can be released only once the delivery has failed or been cancelled, so a delivery that can still succeed never loses its row. If the row is pruned and a redelivery inserts it again, the first delivery no longer owns it.
- One stop-grace deadline covers draining the webhook server, finishing deliveries and releasing the interrupted ones. Deliveries are interrupted after nine tenths of it, which leaves time for the release.
- The store deletes the remaining rows of failed and cancelled deliveries itself as it closes, after the last queued write. An interrupted delivery is therefore released even if the write queue was full when shutdown started.

#### Known limits

- If `foremand` is killed, or its SQLite writer panics, the rows of unfinished deliveries stay recorded.
- If a delivery is still executing a step that cannot be cancelled when the store closes, its row stays recorded whether or not it then succeeds.

### chore(workflow): remove hc-coordinator skill

#### What changed

Foreman removed `hc-coordinator` from its Workflow package and release installer, along with the skill's pull request watcher test.

#### Why

Distribution of the skill is moving to the shared skills repository. [vulcancodehq/skills#90](https://github.com/vulcancodehq/skills/pull/90)

## 0.317.2 — 2026-12-22

### fix(supervision): never re-arm a PR that was deliberately disarmed

#### What changed

- After a person or `foreman disarm` switches off a PR's auto-merge, foremand no longer arms or merges the PR on its own while its head stays the same. This also holds for a disarm made while foremand was down.
- Arming the PR on GitHub, by its lane or with `foreman rearm --pr` ends the hold. So does the approval of a head that was pushed after the disarm.
- `foreman rearm` without `--pr` skips a disarmed PR and names the command that arms it.
- A `foreman rearm --dry-run` without `--pr` and without GitHub access no longer plans to arm PRs it could not check.
- If foremand cannot tell whether a disarm still applies, it leaves the PR disarmed.
- A PR that its own lane disarmed before handing it back is still armed after approval.

#### Why

foremand arms a PR when Pair review passes, when the last required check passes and when Visual QA publishes a delegated pass. None of these looked at whether somebody had switched auto-merge off in the meantime, and an unwanted merge cannot be undone.

#### Decisions

- One check guards every automatic path. It reads the latest arming event, the latest force-push and the head commit in the same GitHub read that already precedes arming.
- GitHub gives no push time for an ordinary push. A new head counts only if it was force-pushed or committed after the disarm.
- `foreman rearm` without `--pr` arms a newer head only after Pair review has passed on it.
- All lanes act as one GitHub App. A disarm counts as the lane's own only if the bot that opened the PR made it, and the stored lane events show that it fell in a run that ended by handing the PR back. If pruning may have removed part of that history, the PR stays disarmed. No new table is needed.

### fix(supervision): fire time-based PR alerts and not_before gates on time

#### What changed

- `foremand` emits `pr_attention_changed` for `disarmed` alerts, `clean-disarmed`, `review-stalled` and `required-check-missing` when their threshold passes. It no longer needs a webhook or a sync, and host pressure does not delay it. If a branch comparison with GitHub is in progress, the alert follows when that ends.
- An issue held only by `not_before` emits `became_ready` when that UTC date begins.
- After a restart, alerts resume for every repository that has synced before, even if GitHub is unreachable or `foremand` starts without GitHub credentials.
- Scheduled work starts as its due second begins. Before, it could start almost a second late.

#### Why

These conditions become true because time passes, but `foremand` only evaluated them when a webhook, a sync or a sidecar observation arrived. A 30-minute disarm alert was seen 24 minutes late.

#### Decisions

- Two pure functions in `foreman-contract`, `next_attention_change` and `next_date_gate`, return the next instant at which time alone changes a result. `evaluate_pr_attention` takes its thresholds from the same rules, so the two cannot disagree.
- Every projection of a repository schedules its next threshold on the wake schedule from #1950, under a new `Watch` key. A repository with no pending threshold schedules nothing. A wake whose threshold no longer applies runs once and settles.
- A scheduled run does nothing for a repository that has never synced, even if webhooks have already recorded a state for it. Webhooks and the first sync still report its due alerts. If a sync is in progress, the run waits for it first, so a threshold that passes just before the first sync is recorded is not lost.
- The limit of four concurrent runs counts only Visual QA, so slow Visual QA passes cannot hold an alert back.
- The wake driver looks for synced repositories when it starts, so this does not depend on catch-up sync. Alerts do not wait for the first sync either. They work from stored data, so an alert can precede the news that its pull request merged while `foremand` was down.
- Branch comparisons are lost on a restart, and without them a stale issue looks ready. When one is missing, a scheduled run still emits alerts but keeps the previous readiness. It retries after 15 seconds, doubling to 5 minutes. Projections from webhooks, syncs and sidecar observations are unchanged.
- A scheduled run waits at most 60 seconds for branch comparisons, then goes on without them in the same way. Otherwise a slow GitHub could use up the run's five-minute limit and cancel every alert. Comparisons that finished are kept for the retry.

#### Known limits

- A lane that exits does not schedule its `required-check-missing` threshold by itself. The next webhook, sync or scheduled run does (#1959).
- If GitHub is unreachable when a `not_before` date begins, and an open issue in the repository has no branch comparison yet, `became_ready` waits until GitHub answers.

## 0.317.1 — 2026-12-22

### fix(ingress): apply PR merges and updates using GitHub timestamps

#### What changed

- `foremand` applies a merge event as soon as it arrives, whatever it last recorded for that PR. It emits `pr_merged` and settles the lane without waiting for a sync.
- After `foreman pr-close`, GitHub's `closed` event retires the PR's lane, even if a later event for that PR arrives first.
- `pr-close`, `pr-ready` and `disarm` now hold the PR's lock from reading it to recording the change, as `rearm` already did. A webhook that lands during the command is no longer overwritten.
- A delayed push event no longer replaces a newer head that `foremand` has already seen on GitHub, including one that `pr-ready`, `disarm`, `rearm` or post-approval arming confirmed. A push made after that point still applies, even if a later PR event arrives before it.
- `foremand` logs one `pull request event` line per processed event, with the PR, the action, when it arrived and the final outcome. A skipped out-of-date event also shows GitHub's time for the event and the time already stored.

#### Why

`foremand` stamped a PR's row with its own clock when it recorded a check, a review or an arming change. A merge often follows its last check within a second or two, so GitHub's merge event looked older than the row and was skipped.

#### Decisions

- A PR's `updated_at` holds only GitHub's time and never moves back. Recording a check or a review leaves it alone. Changes `foremand` makes store the time GitHub returns with its reply, so there are no extra requests.
- If GitHub's reply to a change has no valid time, the command reports an error instead of success.
- A PR first seen without a time is stored with time 0. An update without a time never replaces a dated row, except for a merge or a close that is already recorded.
- `foremand` remembers GitHub's latest time at which each open PR's stored head was known to be current, and nothing older moves that head. A command's own time counts only if GitHub's reply shows the same head. Otherwise the time of its read counts, so a push that lands during the command is kept. After a restart, the row's stored time is the starting point.
- A merge is final on GitHub, so a merge event always applies. The row keeps newer closing issues, auto-merge state and time.
- Catch-up sync skips PR updates older than the stored row, so a sync already in flight cannot briefly undo a newer change. Merges still apply.

#### Known limits

- If a PR was closed without merging just before the upgrade, and the old version had stamped its row with a later local time, `foremand` keeps it open until GitHub next updates that PR. Merged PRs are not affected.
- If `foremand` restarts before a delayed push event arrives, and a later PR event was already applied, that push is skipped. The next catch-up sync or push stores the current head.

### fix(visual-qa): schedule Visual QA retries on a dedicated wake schedule

#### What changed

- A failed Visual QA assessment on an open pull request is retried when its backoff ends. It no longer waits for the catch-up sweep, and unrelated webhooks or host pressure do not postpone it.
- An assessment that `foreman-qad` refuses for capacity, cancels, or never accepts because it is unreachable or shutting down is retried after 15 seconds, doubling to 5 minutes. It does not count towards the six failures.
- A Visual QA pass that fails on a GitHub or sidecar error uses the same backoff, or waits until GitHub's quota resets when the error gives a reset time.
- An assessment task that panics or stalls while preparing frees the pull request and schedules the next attempt.
- Once shutdown starts, `foremand` sends no new assessment to `foreman-qad`, including one that was still connecting.
- A completed assessment is remembered for as long as its pull request stays on that revision. Before, 256 later results could push it out and the head could be assessed again.

#### Why

`AssessmentJobs` recorded when a retry was due, but nothing woke up at that time. The retry waited for the catch-up sweep, which webhooks postpone and host pressure switches off. A capacity refusal recorded no retry time at all.

#### Decisions

- `core/wakes.rs` holds a pure schedule: the earliest due time per key, with one run per key. `daemon/reconciler.rs` drives it with at most four runs at once, at least a second between two runs of a key, and a five-minute limit on each run. Later work on event-driven wakeups builds on both.
- A failed pass and a failed assessment have separate wake keys. A pass reruns for whatever revision is live. An assessment retry runs only for the head, base and policy that failed, so an old deadline never starts an assessment of a new head.
- Due times use the injected clock. The spacing between runs uses Tokio time, and the driver sleeps at most 15 seconds, so neither a clock step nor host sleep can hold a retry back for long.
- A refused pull request assessment now waits out its backoff for webhooks and syncs too. Default-branch assessments keep their previous backoff and get no scheduled retry yet (#1956).
- Preparing an assessment is limited to 10 minutes, and a stall there counts as a failure.
- Arming a pull request after a delegated acceptance pass runs after the Visual QA lock is released. In a scheduled run it has its own task, so the run's time limit cannot cut it short.
- `RetryBackoff` moved from the PR checks to `core/wakes.rs` so that both use one definition. Its stored form is unchanged.

### fix(ipc): expire idle sidecar connections quietly with pool TTL

#### What changed

- A sidecar that reaches its read timeout on a connection with no request in progress closes it and logs at debug level. A peer that stalls part-way through a frame still logs the `Unix RPC read timed out` warning.
- `UnixRpcPoolConfig` has a new `idle_ttl`, 3 seconds by default. A pooled client drops a connection that has been idle for that long and opens a fresh one. Zero disables reuse.

#### Why

The sidecars logged 2,888 read timeout warnings in 8.5 days, nearly all for healthy pooled connections with nothing to say, and those warnings hid real stalls. The same connections carried a race: a call that is never retried could pick one up just as the server closed it.

#### Decisions

- The 3-second default sits below the shortest server read timeout, the 5 seconds of `foreman-brokerd`.
- The pool checks idle times when it takes a connection out and when it puts one back, so there is no cleanup task. The second check closes older connections that steady traffic never reaches, which would otherwise hold server slots.
- This narrows the race but cannot remove it. The server's clock starts when it sends a response, and the client's starts when it returns the connection to the pool. Calls that must not run twice stay unretried.

### docs(agents): let hc-coordinator runs merge with admin rights

#### What changed

`AGENTS.md` makes `admin` the standing merge policy for `hc-coordinator` runs in this repository. The coordinator merges the exact commit that every reviewer passed, without arming auto-merge or waiting for `Pair review`. Other sessions and lanes still arm squash auto-merge.

#### Why

The founder chose `admin` for these runs. Without the exception, setup asked for a merge policy each time and reported a conflict with the repository's rules.

#### Decisions

The run's own reviewers replace `Pair review` for these pull requests. The rules for titles, bodies, issues and change fragments do not change.

## 0.317.0 — 2026-12-22

### feat(workflow): add the hc-coordinator skill

#### What changed

Workflow ships `hc-coordinator`, a skill for Claude Code, Codex and Antigravity that runs waves of pull requests through `hc` terminals. One agent implements each pull request and independent reviewers check it until all pass on the same commit. The user chooses the work source (a plan with an optional tracker, a list of issues or an epic), the models and efforts, and the merge policy.

#### Why

The same protocol was pasted into each effort by hand with the models, paths and Foreman's own checks written into it.

#### Decisions

- The skill holds no repository's rules. It reads them from the target repository and copies them into each brief.
- The merge policy has no default. `admin` bypasses required checks, so the user must choose it.
- `auto` waits for GitHub's required checks and approvals, then merges the approved commit itself. GitHub's own auto-merge would also land a commit pushed after the approval.

## 0.316.3 — 2026-12-22

### fix(lanes): take route models from the roles file

#### What changed

Configure implementer models and effort per harness in `/etc/foreman/roles.json`. Explicit primary routes require a configured harness, and automatic failover skips harnesses with no entry. `foreman config --explain --route` reports the selected route, model and effort.

#### Why

Cross-harness launches could use a built-in model or the harness CLI's defaults. Foreman now supplies the selected model on every native invocation.

## 0.316.2 — 2026-12-22

### fix(qa): publish delegated acceptance checks and arm covered PRs

#### What changed

Foreman publishes the Visual QA check for Pair-approved acceptance-only PRs. Covered and validated changes can auto-arm. Design PRs use the linked product issue's design approval for both webhook arming and `foreman rearm`.

#### Why

Acceptance-only PRs could stall after Pair approval even when an active grant or role covered the change.

#### Decisions

The attestation records the authority identifier verbatim. Foreman validates the files at the PR head against the default-branch policy and publishes an action-required check when delegation is withheld.

## 0.316.1 — 2026-12-22

### docs(pair): point review adapters to the roles file

#### What changed

The Claude Code, Codex and Antigravity Pair review adapters and the Claude Code host README name `/etc/foreman/roles.json` as the source of the reviewer model and effort.

#### Why

Foreman retired the legacy role-selection layers. Operators use the roles file to configure the reviewer model and effort.

## 0.316.0 — 2026-12-22

### feat(refine): generate subagent assignments with the brief

#### What changed

`foreman refine --brief-file` writes drafter, verifier and correction assignments beside the brief and reports their paths. The coordinator uses those paths to delegate with one-line prompts.

#### Why

Generated assignments carry the inputs, write boundaries and reply limits for each role without the coordinator rebuilding them for each dispatch.

#### Decisions

The command stages the assignments and brief together and publishes the brief last. The version 1 receipt schema accepts older receipts, and Antigravity verifiers still use the read-only `research` subagent.

### fix(test): match Antigravity entry host guidance

#### What changed

The installed Antigravity entry test checks for `agy` as the `<host>` value alongside `write_file`.

#### Why

#1898 shortened the Antigravity entry instructions and removed the literal `--host agy` flag.

## 0.315.2 — 2026-12-22

### fix(refine): preserve carried decision subsections

#### What changed

Refinement apply accepts recorded decision questions, answers, and resolution markers carried in the draft. Compact apply output reports how many decision subsections were kept and added.

#### Why

The drafting brief asks drafters to carry recorded decisions. Apply rejected some of those headings and callers needed the full diff to check preservation.

#### Decisions

Same-date questions are matched by question ID. Only dated decisions can be added by apply. Decision counts are optional in output format 1 and appear in compact output.

## 0.315.1 — 2026-12-22

### docs(coordinator): shrink Foreman startup context

#### What changed

The entry confirms explicit route IDs directly. The entry and coordinator skills load route-specific and exceptional guidance from named references when it applies.

#### Why

Coordinator startup needs room for live state, notices and handoffs across all supported hosts.

#### Decisions

Check per-host rendered byte budgets for both skills and keep the startup estimate below 10,000 tokens, including the route listing used by plain-language requests.

## 0.315.0 — 2026-12-22

### feat(bootstrap): add a compact coordinator startup digest

#### What changed

The coordinator reads `foreman bootstrap <repo> --startup --json` for its initial plan, authority readiness, and owed actions. The digest shows each notice message once and condenses healthy probes and matching authority coverage.

#### Why

Combining four startup reads lowers the coordinator's context use before it starts processing events.

#### Decisions

The startup digest uses a dedicated output-format-1 result. Its event cursor and owed actions derive from the same SQLite snapshot as the plan.

## 0.314.0 — 2026-12-22

### feat(coordinator): keep refinement guidance under 2,500 bytes

#### What changed

The coordinator reads a compact refinement guide and opens separate references for exceptional paths. The brief-file JSON receipt reports whether to pass `--validate-visual`.

#### Why

Common refinement wakes need less context and can select Visual QA validation from a structured receipt.

#### Decisions

The output format 1 schema accepts older brief receipts. The byte limit applies to the rendered guide on each supported host.

## 0.313.0 — 2026-12-22

### fix(refine): compare lane bases during dry runs

#### What changed

Refine apply and refresh dry runs use the same GitHub base comparison as live commands. Apply accepts drafts behind unrelated commits and refuses when the comparison is unavailable. Refresh previews report the same cleared reasons as live refresh.

#### Why

Release commits advance the default branch while drafts are in flight. Dry runs need the comparison to decide whether those commits affect the draft's lane.

### feat(coordinator): link reconcile actions to short guides

#### What changed

Reconcile actions include a coordinator guide and a Foreman command where applicable. Coordinator references now use short, linked sections.

#### Why

Coordinators can read the procedure for the action at hand without loading several large reference files.

### feat(coordinator): measure context from Claude Code transcripts

#### What changed

`pnpm measure:coordinator` reports host baseline, startup and per-issue refinement token counts, plus coordinator reference reads outside the startup set. It reports invalid transcript lines before emitting totals.

#### Why

Coordinator context checks can use the same measurement across changes without recalculating it by hand or sharing the transcript.

#### Decisions

Each API call contributes its own output to its step. The script allocates intervening context growth by the byte length of each arriving JSONL record and divides shared refinement costs evenly among the pass issues.

## 0.312.1 — 2026-12-21

### fix(refine): prefer local base tree and parallelize GitHub visual scenario hydration

#### What changed

- `VisualTree::open` now prefers a materialized local base tree (`LocalVisualTree`) at the exact pinned `default_branch_sha` before falling back to GitHub API reads.
- On the GitHub fallback path, `VisualTree::inventory` traverses directory levels with bounded concurrency (`MAX_VISUAL_GITHUB_CONCURRENCY = 8`) and `VisualTree::read_many` fetches scenario blobs concurrently in deterministic input order.
- `visual_brief_evidence` and `missing_design_scenarios` use `VisualTree::read_many` instead of sequential per-scenario awaits.

#### Why

Hydrating ~100 Visual QA scenarios on `foreman refine --brief-file` previously made ~129 sequential GitHub API calls even when the pinned base commit was already materialized locally, taking ~49 seconds and hitting the default 30-second CLI RPC timeout.

## 0.312.0 — 2026-12-21

- feat(refine): require design or explicit decision when extending an approved\_design screen (#1923) ([8bacca9](https://github.com/vulcancodehq/foreman/commit/8bacca9d18f7bd4ff155bd00fb74ebc60c629c6e)).
- fix(ipc): handle macOS Seatbelt set-ID stripping in config test (#1922) ([a1eade1](https://github.com/vulcancodehq/foreman/commit/a1eade1f953325235418d69b90cb5ab9abc7bc5a)).
- fix(doctor): isolate doctor e2e tests from host config files (#1921) ([6e08858](https://github.com/vulcancodehq/foreman/commit/6e08858558d5b4abdadbfb16e2c603317cb99ab2)).
- fix(foremand): isolate live nested Seatbelt tests for sandboxed runs (#1920) ([c19444d](https://github.com/vulcancodehq/foreman/commit/c19444d1aefeb5adbb20573d64f8cad760819579)).

## 0.311.2 — 2026-12-21

- fix(refine): restore visual\_qa brief hydration, design scenario listing, and apply validation parity (#1919) ([3c14248](https://github.com/vulcancodehq/foreman/commit/3c1424843b6d897425058f72fa8fd2f5135a65ae)).
- fix(qa): wait for Pair review approval before dispatching PR Visual QA (#1918) ([41b613e](https://github.com/vulcancodehq/foreman/commit/41b613e6858a2f679900237c01a7fd9a7adf3fe1)).

## 0.311.1 — 2026-12-21

- fix(qad): inline input.json for Codex vision, pass baseline flag, and record verdict diagnostics (#1917) ([2adf01a](https://github.com/vulcancodehq/foreman/commit/2adf01a714cc065c5f9deb60f1515c740523c2ee)).

## 0.311.0 — 2026-12-21

### feat(roles): configure refinement roles per harness

#### What changed

The roles file stores a refinement drafter and verifier for each configured harness. `foreman roles show` and coordinator context report those entries. Earlier single entries still apply to their model's harness.

#### Why

Claude, Codex and Antigravity coordinators can share one roles file while using the refinement models selected for their host.

## 0.310.0 — 2026-12-21

### feat(roles): support Gemini Helium on Antigravity

#### What changed

Antigravity roles can select `gemini-helium` at `low`, `medium`, `high` or `xhigh` effort.

#### Why

Operators can choose Gemini Helium for Foreman lanes, Pair review or coordinator refinement.

## 0.309.0 — 2026-12-21

### feat(roles): retire legacy role selection layers

#### What changed

Native lanes, primary reviews, and Visual QA assessments require role choices in `/etc/foreman/roles.json`. Pair config, sidecar status, Foreman doctor, and repository lint report the retired keys in the files they read.

#### Why

Removing the roles file used to reactivate stale model and effort settings. Set the daemon roles with `foreman roles set` before upgrading.

## 0.308.0 — 2026-12-21

### feat(lanes): load implementer and designer settings from the roles file

#### What changed

Native lanes read implementer and designer settings from `/etc/foreman/roles.json` for each launch request. The ledger records the selected harness, model and effort so resume can reuse them. Configuration explanations show the source, and doctor checks the file and its daemon roles.

#### Why

The host can choose models centrally and see which file supplies them. A configuration update applies to new lanes while existing lanes can resume with their original selection.

#### Decisions

An absent file enables legacy Pair layers. A read or validation failure refuses affected launches before the ledger reserves a lane.

## 0.307.0 — 2026-12-21

### feat(lanes): give each lane a short private temporary root

#### What changed

Lanes get a private temporary directory with a nine-byte name in their account's workspace root. Cleanup still reclaims temporary directories left by older releases.

#### Why

The documented workspace root leaves room for Unix socket paths used by lane tests on macOS.

## 0.306.2 — 2026-12-21

### fix(ci): repair Visual QA gate ordering and packaging hangs

#### What changed

An existing non-UI Visual QA pass stays valid when a file refresh returns no listing and the attestation still matches the live revision and policy. Native bundle packing and archive inspection use asynchronous child processes.

#### Why

A duplicate webhook could revoke a current non-UI pass, and a stalled `tar` could block the event loop that runs the packaging test timeout.

#### Decisions

Reuse the existing Visual QA backfill condition and let the existing test runner stop a stalled archive command.

## 0.306.1 — 2026-12-21

### fix(lanes): reconcile unbound lanes on closed issues

#### What changed

`foreman verify` now matches unbound lanes on closed issues to recent linked merges and retires stale exited lanes once their linked PRs are closed. Foreman records the PR it observes at lane exit and can bind a newly opened or linked PR to the latest exited attempt.

#### Why

An unbound exited lane could keep a closed goal pending verification after a manual merge or issue closure.

## 0.306.0 — 2026-12-21

### feat(coordinator): select refinement models from the roles file

#### What changed

Foreman now supports `drafter` and `verifier` in the root-owned roles file. Coordinator context supplies the model, effort, harness and subagent selector, and each host uses the settings for its own subagents.

#### Why

The founder can set different models and efforts for drafting and verification while keeping role selection in one validated file.

#### Decisions

Draft corrections use the drafter role. Missing roles and roles configured for another host use the current host's inherited defaults.

## 0.305.0 — 2026-12-21

### feat(reviewerd): select the reviewer from the roles file per job

#### What changed

Pair resolves the primary reviewer at review and discussion admission. `pair ping` reports the roles file state and the next primary reviewer's settings.

#### Why

Operators can change the reviewer with `foreman roles set reviewer` while the daemon stays live and admitted jobs finish with their selected profile.

## 0.304.0 — 2026-12-21

### feat(qad): select the Visual QA model from the roles file

#### What changed

Visual QA selects its backend, model and optional effort from the root-owned `qa` role at the start of each assessment. `pair qa-ping --json` reports the effective selection and the state of the roles file.

#### Why

Operators can switch the model and effort for the next Visual QA run with `foreman roles set qa`.

#### Decisions

An absent file uses the legacy QA layers. An untrusted or invalid file refuses an assessment before requesting credentials. With a configured `qa` role, the system executable override applies when the selected backend matches `qad.json`'s backend.

## 0.303.8 — 2026-12-21

### fix(lanes): run cache and IPC fixtures in sandboxed lanes

#### What changed

The cache and IPC tests create fixtures under the process temporary directory and register its ancestors with the existing test-only helper. The socket test sizes its filename from the fixture directory's byte length.

#### Why

Seatbelt denies lane writes to `/tmp`. The lane's private umask also masks fixture directory modes during creation, so the cache tests set the required modes after creating the fixtures.

## 0.303.7 — 2026-12-21

### fix(e2e): gate the exec slot renewal test on its heartbeat

#### What changed

The mock daemon's first heartbeat unlocks the child command's stdin. The test verifies that the granted lease is renewed before its single release.

#### Why

The previous three-second deadline could expire on a loaded runner before the heartbeat reached the mock daemon.

### fix(qad): preserve default-branch Visual QA outcomes

#### What changed

Default-branch Visual QA records merge outcomes in `qad.db` and adds scenario results or a redacted failure cause to the GitHub check and QA daemon feed. The daemon also logs the redacted cause on a blocked assessment.

#### Why

An operator can identify the failing capture or assessment from the check, log or database.

#### Decisions

The daemon saves the outcome before check publication. A retry for the same merge and policy replaces the stored outcome.

### fix(webhook): accept causally linked synchronize after newer metadata event

#### What changed

A late `pull_request.synchronize` can advance an open pull request when its `before` SHA matches the stored head. Foreman retains newer pull request metadata, discards stale merge-state evidence, and refreshes the new head.

#### Why

GitHub can deliver a newer edit before the webhook that reports the head change. That delivery order could leave Foreman tracking the previous commit and block verification of the new head.

#### Decisions

Track the latest head observation for each open pull request in memory. This rejects an older move after a force-push restores its starting SHA. Local conflict checks retain the stored pull request timestamp. Use `after` when the nested head SHA is missing and require the two SHAs to agree when both are supplied for a late move.

## 0.303.6 — 2026-12-21

### fix(lanes): run doctor and soak tests inside sandboxed lanes

#### What changed

The doctor cache test uses the process temporary directory. The doctor test and soak child register that directory and its ancestors before checking the cache root or starting the daemon.

#### Why

Seatbelt denies writes to `/private/tmp`, and the lane's writable temporary directories lie beneath a founder-owned ancestor.

#### Decisions

Only test dependencies enable registration. Ownership and permission checks can recognize registered directory identities at ancestor steps. The cache root and daemon leaf directories still undergo their regular checks. The doctor fixture sets the account directory mode explicitly so it works with the lane's umask.

### fix(qa): identify QA App PR reviews via verified App bot identity

#### What changed

Visual QA recognizes and supersedes reviews from the verified QA App bot when GitHub omits `performed_via_github_app`.

#### Why

GitHub's pull request review list can identify the App only through its bot account. The Visual QA gate waited for an App review even after the QA bot had approved the head.

#### Decisions

The broker verifies the canonical slug through the authenticated App endpoint and returns it with the App ID. The QA daemon checks the ID against its configured pin. Lookup failures leave the token usable and are retried on subsequent QA token requests.

## 0.303.5 — 2026-12-21

### fix(reviewerd): cap Antigravity prompts and show candidates before diffs

#### What changed

The reviewer daemon fits Antigravity prompts to 128 KiB and marks inline diffs
it shortens. Split verification puts candidates before the diff and its file
list for every backend.

#### Why

Antigravity can silently truncate oversized prompts, hiding parts of the diff
and the findings a verifier is there to check.

## 0.303.4 — 2026-12-21

### fix(workspace): pass scoped safe.directory when fetching bare mirror

#### What changed

Workspace checkout writes the validated canonical mirror path to a private `0600`
Git config file. Both the heads fetch and the fallback fetch by commit SHA pass
the file as `GIT_CONFIG_GLOBAL`. Checkout removes the file when it finishes.

#### Why

Restricted lanes fetch from founder-owned mirrors using isolated Git
configuration. The local `git-upload-pack` child inherits the file and uses its
`safe.directory` entry for Git's ownership check.

## 0.303.3 — 2026-12-21

### fix(reviewerd): raise the open-file limit for discussion tests

#### What changed

The `reviewerd_e2e` harness raises the test process's soft open-file limit once before opening a reviewer service. Failed jobs log their state, error and process limits before the harness asserts that the job consumed its scripted answers.

#### Why

Concurrent review and discussion tests could exhaust the 256-descriptor limit inherited by sandboxed macOS lanes.

### fix(diagd): enable SessionCreate in launchd plist for macOS Chromium

#### What changed

The bundled `foreman-diagd` LaunchDaemon plist and `foreman-diagd --render-launchd` set `SessionCreate` to start the daemon in its own audit session.

#### Why

On macOS 15, headless Chromium fails its Mach port rendezvous in the default system session after the daemon drops privileges to `foreman-diagnostic`.

## 0.303.2 — 2026-12-20

### fix(reviewerd): preserve sanitized split review error details

#### What changed

Failed split reviews include bounded backend diagnostics in Pair results and reviewer logs. Antigravity errors include details from the error event or unsuccessful result.

#### Why

Operators need to distinguish a subprocess exit, an invalid response and a provider failure when a split review blocks a pull request.

#### Decisions

#1854 revises the split-review error handling from #1670. The daemon scrubs backend errors before recording them, and Antigravity scrubs brokered credentials before clipping event diagnostics.

### fix(lanes): allow toolchain caches on single-account hosts

#### What changed

`foremand` accepts `caches_root` when both lane routes use one account. Launch, resume and doctor use the `primary` cache directory for that account.

#### Why

The daemon refused to start when a host configured managed caches and mapped both routes to the primary account.

## 0.303.1 — 2026-12-20

### fix(git): seal base-tree root after renameat for macOS 15 APFS

#### What changed

Base-tree publication seals descendants before renaming the staging directory and then seals the published root to `0555` through its open directory descriptor.

#### Why

macOS 15 APFS can return `EACCES` from `renameat` when the source directory lacks owner write permission.

## 0.303.0 — 2026-12-20

### fix(lanes): preserve departing port leases across restart

#### What changed

`foremand` records departing processes when their lanes park and restores their port reservations before admitting new lanes after a restart. It stops the recovered processes in the background and releases each port block after exit.

#### Why

A parked lane's process can survive a daemon restart. Its port block needs to stay reserved even when a resumed generation has acquired a different block for the same attempt.

### feat(coordinator): reduce startup context

#### What changed

Coordinator startup keeps its full launch and readiness sequence. The entry
loads filing and status guidance on demand, and the coordinator loads candidate
handling and grant policy as needed. Host route listings return summaries.

#### Why

The startup budget now covers the rendered entry and coordinator skills,
startup reference, and representative CLI payloads for all three hosts.

### fix(contract): keep lint findings in sync with the command-results schema

#### What changed

The command-results schema now accepts `visual-companion-invalid`. Contract tests validate every fixture's lint JSON and require the schema to list each implemented lint rule exactly once.

#### Why

Foreman already emits `visual-companion-invalid`, so schema validation rejected otherwise valid lint results.

### fix(e2e): repair compact routes parity check

#### What changed

The routes parity test verifies compact host listings and checks full entries through `--route`.

#### Why

The test expected `writes` on every listing row after #1848 moved that field to full entries, failing both Rust jobs on `main`.

## 0.302.1 — 2026-12-20

### fix(lanes): persist revoked lane capabilities across restart

#### What changed

Foreman records unexpired lane capability revocations in SQLite and consults them when authorizing general lane RPCs. Resume records the previous binding as revoked in the transaction that moves the attempt to `resuming`. An unexpired matching capability can still retry parking the same PR.

#### Why

A failed stop can leave a revoked capability bound to a running lane. A resume can also temporarily make a previous binding active. Persisted revocation keeps both bindings revoked across daemon restarts.

### fix(pair): diagnose stale workflow bases on first push

#### What changed

Pair reports `stale_workflow_base` when GitHub refuses first-push branch creation and the lane's base has a different workflow tree from the default branch. The diagnostic tells the implementer which branch to rebase onto before retrying.

#### Why

Workflow changes on the default branch can turn an older lane's first push into a generic GitHub permission error even when the lane changed no workflows.

#### Decisions

Pair reads the workflow tree IDs only after a permission refusal. An unreadable or equal comparison returns the original refusal.

## 0.302.0 — 2026-12-20

### feat(cli): report counts in compact refine apply JSON

#### What changed

`foreman refine --apply --json` reports `kept`, `added`, and `dropped` choice counts for dry runs and live applies. Add `--diff` to include the full choice text and removal reasons.

#### Why

Repeated choice text can dominate apply results and consume coordinator context.

#### Decisions

Output format 1 accepts both choice forms. The CLI computes counts from the full daemon response.

### feat(coordinator): keep refinement draft reads in subagents

#### What changed

The coordinator hands off refinement briefs and drafts by path. The verifier returns disputed points and open questions, and a dedicated subagent makes any small draft corrections once per candidate per wake.

#### Why

Reading briefs, drafts and code and editing drafts in the coordinator session consumed most of the context in the measured refinement pass.

#### Decisions

Use the verifier's verbatim question list for rulings and compact apply previews for validation. A failed correction or corrected preview ends the candidate for the wake.

## 0.301.0 — 2026-12-20

### fix(visual-qa): persist viewport baselines and stop retrying refusals

#### What changed

Visual QA validates baseline keys before capture and can persist and reuse baselines for viewport keys such as `1440x900@1`. Foreman ends retries for a refused assessment until the PR head, base or Visual QA policy changes.

#### Why

The baseline cache rejected Foreman's viewport keys after capturing both revisions. Retrying the same refused request repeated the captures and left the Visual QA gate blocked.

#### Decisions

Baseline keys use separate directory levels. Existing cache entries at the old paths are recaptured on demand. A vision finding outside the captured image remains retryable.

### feat(lint): order synthetic seed leaves before UI implementation

#### What changed

Foreman filing puts synthetic seed population in its own Epic leaf after its backend prerequisites and before UI implementation. Lint warns when that leaf fails to natively block an open UI sibling in a repository with Visual QA configured.

#### Why

Populated synthetic states let implementers inspect new screens and let Visual QA verify those screens on their implementation PRs.

## 0.300.1 — 2026-12-20

### fix(diagd): default subprocesses to a UTF-8 locale

#### What changed

Diagnostic PR checks and replay commands get a platform UTF-8 `LC_ALL` fallback.

#### Why

PostgreSQL 18 can abort at startup on macOS when a headless recipe runs with an empty locale environment.

#### Decisions

Use `en_US.UTF-8` on macOS and `C.UTF-8` elsewhere. Preserve nonblank locale values and inherit the replay locale for a blank drive override.

## 0.300.0 — 2026-12-20

- feat(qa): execute full Visual QA recipe replay with mirror handoff and host Playwright (#1824) ([f77c8f7](https://github.com/vulcancodehq/foreman/commit/f77c8f722666b77efb810bf2c534a3c72d05be27)).

## 0.299.0 — 2026-12-20

- test(foremand): avoid redundant watch ticks in pr\_check backoff test (#1823) ([ce5a263](https://github.com/vulcancodehq/foreman/commit/ce5a263362e66cc390274f16c83e0eaa9c051838)).
- feat(supervision): publish local pr\_check GitHub Check Runs and automate diagd mirror handoff (#1822) ([78cc4f5](https://github.com/vulcancodehq/foreman/commit/78cc4f5697c493a6bcdd4bc49b86bc27b5299381)).

## 0.298.0 — 2026-12-20

### feat(supervision): orchestrate configured diag.pr_check runs automatically in foremand

#### What changed

Foreman automatically dispatches configured PR checks for same-repository heads targeting the default branch. The diagnostic runner uses one isolated checkout for frozen setup and ordered commands. Updated and closed PRs cancel superseded jobs, and the watch stream reports when jobs start or are held.

#### Why

Repository-configured diagnostics can run as PRs arrive and during catch-up without a manual invocation.

#### Decisions

Foreman reads policy from the pinned default-branch commit and retains per-head execution outcomes for deduplication. The diagnostic socket verifies the peer and enforces the execution limit.

## 0.297.0 — 2026-12-20

### feat(qa): orchestrate UI Visual QA and default-branch Visual QA in foremand

#### What changed

Foreman attests eligible UI pull requests from trusted scenario and recipe evidence and dispatches Visual QA in the background. It also assesses newly eligible declarations on default-branch merge commits and publishes their outcomes to the watch stream.

#### Why

Open pull requests and merged scenario introductions need live Visual QA results after webhook delivery or catch-up sync.

#### Decisions

PR assessments use the live head, trusted base and policy as their identity. A merge assessment has a separate identity and publishes its own check through the QA App.

## 0.296.0 — 2026-12-20

### feat(lanes): provision Seatbelt-allowlisted per-account toolchain caches and Rust PATH

#### What changed

Lanes can provision and reuse per-account Rust, Go and pnpm caches under `caches_root`. Launch and resume add the account's cache to the Seatbelt write-fence and expose the cache environment and Rust tools to builds. `foreman doctor` checks the configured cache permissions, ownership and paths.

#### Why

Persistent caches avoid downloading toolchains and dependencies into each fresh workspace. Managed lane binaries keep precedence on `PATH`.

#### Decisions

Host setup creates separate cache roots for the primary and routed accounts. The existing lane launcher creates the private toolchain directories as the lane user.

## 0.295.0 — 2026-12-20

### fix(supervision): add CPU pressure hysteresis and stop routine coordinator pressure wakes

#### What changed

CPU pressure uses consecutive polls and separate entry and recovery thresholds. Kernel memory pressure applies immediately. Repository event subscriptions skip host pressure transitions, which remain available on the unscoped stream.

#### Why

Short CPU load fluctuations during builds could repeatedly block admissions and wake every repository coordinator.

#### Decisions

The default one-minute CPU load thresholds are 2.5 per core for warn and 3.5 for critical. Each boundary requires three consecutive readings to enter or recover, and recovery uses 80% of the entry threshold. Launch and resume admission use the governor's confirmed pressure, visible in `foreman capacity` and `foreman status`.

### feat(doctor): detect macOS Spotlight indexing on managed roots and document exclusion

#### What changed

On macOS, `foreman doctor` checks configured workspace, mirror, base and trash directories for Spotlight indexing and names the paths to add to Search Privacy. The setup guide explains how to exclude a shared Foreman directory.

#### Why

Spotlight can spend substantial CPU and memory on the directory changes created by lane clones, builds and cleanup.

#### Decisions

Doctor reads Spotlight's exclusion and volume settings with a fixed deadline. It warns for confirmed indexing and skips an indeterminate result. The founder status response includes the configured trash directory so doctor can cover custom layouts.

### feat(cli): make refine --apply dry-run and json output compact by default

#### What changed

Refine apply dry runs show affected sections and line counts. JSON apply results use those counts for previews and live writes. Pass `--diff` to include full before/after section text.

#### Why

Coordinators can review apply results without loading entire changed sections into their context.

#### Decisions

Output format 1 accepts both compact and full `changes` entries. The counts match the nonempty lines in the full section diff.

## 0.294.3 — 2026-12-20

### fix(coordinator): use write-capable Antigravity subagent for refinement drafters

#### What changed

Antigravity refinement drafters use the write-capable `self` subagent to write the assigned draft file and return its path and a short summary. Draft verifiers use the read-only `research` subagent.

#### Why

Writing the draft directly to disk keeps the full Markdown out of the coordinator's context.

### fix(store): auto-acknowledge stale notices for already-closed issues and merged PRs

#### What changed

Sync acknowledges notices linked directly to a closed issue or merged pull request whenever it receives that record. `foreman reconcile` omits those notices from its owed actions.

#### Why

A notice recorded after the closure or merge was stored could stay open through subsequent syncs.

#### Decisions

The store reuses the indexed acknowledgement updates in the same transaction as the tracker upsert.

## 0.294.2 — 2026-12-20

- fix(tests): isolate host-only assumptions in lane sandboxes and fix boot-sync test stall (#1812) ([9dee740](https://github.com/vulcancodehq/foreman/commit/9dee7400c172329d157f3fd0c3b1d9e5d92a0082)).
- fix(supervision): enforce PR-body Evidence result markers in merge-plan and arming gates (#1811) ([d4dac0b](https://github.com/vulcancodehq/foreman/commit/d4dac0b6526e9dedac81d3dbe24c3004becaa1c4)).

## 0.294.1 — 2026-12-20

- fix(supervision): re-evaluate post-approval auto-arm when reviews clear changes\_requested (#1810) ([0749a13](https://github.com/vulcancodehq/foreman/commit/0749a139825a981b4064abb2d82403de2b114110)).

## 0.294.0 — 2026-12-20

- feat(planner): port goal.closure\_review tracking and restore coordinator enforcer (#1809) ([3e8af1d](https://github.com/vulcancodehq/foreman/commit/3e8af1dd01518c455de6910c8b80b866ee34d4b0)).

## 0.293.2 — 2026-12-20

- fix(qa): resolve live base revision when backfilling non-UI Visual QA (#1808) ([9b7bb72](https://github.com/vulcancodehq/foreman/commit/9b7bb72f481f3f041593fbcd471a1db0e04b03ae)).

## 0.293.1 — 2026-12-20

- fix(supervision): fall back to head-pinned merge when arming already-clean PRs (#1807) ([1ee53ae](https://github.com/vulcancodehq/foreman/commit/1ee53ae5479ce2a423c4eb1f4d183a1c6af3b74f)).
- fix(lanes): fetch bare mirrors from GitHub HTTPS when checkout\_path is local (#1806) ([550d7a4](https://github.com/vulcancodehq/foreman/commit/550d7a42c9a4c9c6544833a764b63d6ef87541b9)).
- fix(qad): degrade qa.status cleanly when Visual QA App is not installed (#1805) ([2e9aade](https://github.com/vulcancodehq/foreman/commit/2e9aadebfd8069d1f5321481d7299700cdeb42a2)).

## 0.293.0 — 2026-12-20

- feat(lanes): raise default lane capability TTL and make it configurable (#1804) ([09add3c](https://github.com/vulcancodehq/foreman/commit/09add3cf54d707108ca4a5f4b176beb455af67e7)).

## 0.292.0 — 2026-12-20

### feat(supervision): arm and park implementer lanes after Pair approval

#### What changed

Foreman evaluates the current-head merge plan after Pair review or required checks pass. It arms eligible PRs with the repository's merge method and parks the implementer lane once GitHub confirms arming.

#### Why

Review completion can hand control back to the daemon without waiting for another implementer model turn.

#### Decisions

The verification path shares repository gates with `foreman rearm`. Parking retries for the same attempt and PR succeed without a second event.

## 0.291.2 — 2026-12-20

### fix(qa): publish the non-UI Visual QA gate on PR webhooks

#### What changed

Foreman classifies changed PR files against default-branch Visual QA policy and asks the QA daemon to publish the non-UI gate. Pair uses the verified Reviewer App check to report code review status when the caller provides no job.

#### Why

Non-UI PRs could remain blocked by a missing Visual QA check, and Pair could report missing code review even after the reviewer check passed.

#### Decisions

The fast path requires a complete file listing and a commit-pinned comparison for a default-branch PR. It checks both paths of a rename. The Foreman, Reviewer and QA Apps retain separate check ownership, including retirement of stale automatic passes by the QA App.

## 0.291.1 — 2026-12-20

### fix(reviewerd): separate job admission from backend session limits

#### What changed

Each review or discussion uses one job slot. Split concerns run concurrently under the daemon-wide `max_concurrent_sessions` limit, which defaults to the total job limit.

#### Why

A split review used to consume the repository's spare job slots. Separating the limits lets another PR enter the review queue while all three concerns run.

## 0.291.0 — 2026-12-19

### feat(reviewerd): publish the Pair review check lifecycle

#### What changed

Primary review jobs publish an in-progress GitHub check on the reviewed commit and retain its ID through completion. Results, failures, cancellations and stale comparisons update that check. Startup recovery attempts to close checks from interrupted jobs.

#### Why

Pull requests show when a review is running and how it ended.

#### Decisions

GitHub reserves the stale conclusion, so stale review jobs publish a cancelled conclusion with the stale reason.

## 0.290.0 — 2026-12-19

- feat(upgrade,doctor,foremand): manage lane gh relay wrapper and PATH (#1783) ([716d807](https://github.com/vulcancodehq/foreman/commit/716d8072966a98eea900fc389b4b92f86949c672)).

## 0.289.0 — 2026-12-19

- feat(relayd,pair,cli): add relay.gh, createRef branch creation, and foreman relay-gh (#1782) ([7de2317](https://github.com/vulcancodehq/foreman/commit/7de2317f75dfce6fddade3b51655653c97c2f471)).

## 0.288.3 — 2026-12-19

- fix(foremand): allocate sequential serial\_resources in lane prompts (#1781) ([d0d4cd5](https://github.com/vulcancodehq/foreman/commit/d0d4cd52b844bc3476375816ae3d238b6424e7dd)).

## 0.288.2 — 2026-12-19

- fix(upgrade): reload macOS launchd services via bootout and bootstrap on upgrade (#1780) ([875db05](https://github.com/vulcancodehq/foreman/commit/875db055423e4fb53ab71f9483413a486eac899b)).

## 0.288.1 — 2026-12-19

- fix(upgrade): extend post-restart retry window and drop legacy system-assets shim (#1779) ([4e07a1c](https://github.com/vulcancodehq/foreman/commit/4e07a1c572ad23f4d1b57ddcc5c7cd43d4480854)).

## 0.288.0 — 2026-12-19

- feat(upgrade): make foreman upgrade self-healing and idempotent without --force (#1778) ([dba018c](https://github.com/vulcancodehq/foreman/commit/dba018cc0ba3a2179ed578d68dcea2797099cec3)).

## 0.287.0 — 2026-12-19

### feat(upgrade): refresh roles-helper and sidecar LaunchDaemon plists

#### What changed

Upgrades refresh the installed roles helper and unedited sidecar LaunchDaemon plists directly after installing the release. A failed sidecar reload restores the previous plist. Read-only checks compare the installed copies with the current release.

#### Why

Root-owned copies need to stay in sync with the release while preserving the operator's edits to service definitions.

#### Decisions

Sidecar refreshes compare prefix-adjusted property lists and report manual update commands for local edits. The `foremand` LaunchAgent keeps its local settings through the existing merge.

## 0.286.3 — 2026-12-19

- fix(foremand): ingest FOREMAN\_RESULT on lane exit (#1775) ([52d9f8e](https://github.com/vulcancodehq/foreman/commit/52d9f8ec62859c07740b4eef8827838433a03dae)).

## 0.286.2 — 2026-12-19

- fix(harness,runtime): export CLAUDE\_CODE\_TMPDIR to lane tmpdir (#1774) ([6058cbe](https://github.com/vulcancodehq/foreman/commit/6058cbe1e4c33c2be6dea61da0d1f57c006b0d38)).

## 0.286.1 — 2026-12-19

- fix(foremand): hydrate and cache lane base comparisons (#1773) ([4ab2555](https://github.com/vulcancodehq/foreman/commit/4ab25554772980a45a4d29978b804cca3c8d333f)).

## 0.286.0 — 2026-12-18

### feat(contract): support lanes.soft_doc_touches in lint and planner

#### What changed

Repositories can opt additive Markdown paths, globs and sections into `lanes.soft_doc_touches`. Foreman can admit lanes in parallel when their only overlap is covered documentation and ignores covered entries when a base comparison checks the lane's freshness.

#### Why

Sibling leaves with disjoint code changes can contribute to the same reference table or list in parallel. Git still detects merge conflicts on shared lines.

#### Decisions

An anchored selector covers only its named section. Lint rejects overlap with hotspots or serial resource paths and requires disjoint literal directories or suffixes when comparing two globs.

### chore(ci): route release binary builds and PR body check to llm-box

#### What changed

- Routed `aarch64-apple-darwin` in `.github/workflows/release-binaries.yml` through `vars.CI_MACOS_RUNS_ON` (falling back to `macos-15`) and `aarch64-unknown-linux-gnu` through `vars.CI_RUNS_ON` (falling back to `ubuntu-24.04-arm`).
- Routed `.github/workflows/pr-body.yml` through `vars.CI_RUNS_ON` (falling back to `ubuntu-latest`) and dropped the retired `foreman ci-profile` generated header.
- Updated `test/native-packaging.test.ts` and `docs/development.md` to reflect the updated runner routing.

#### Why

GitHub-hosted `macos-15`, `ubuntu-24.04-arm`, and `pr-body.yml` runs consumed the bulk of the organization's hosted Actions quota even though `llm-box` already provides self-hosted macOS arm64 and Ubuntu 24.04 arm64 runners.

#### Decisions

- Whitelisted `release-binaries.yml@refs/heads/main` and `pr-body.yml@refs/heads/main` in the `llm-box` runner group so `workflow_call` from `ci.yml`, manual `workflow_dispatch` on `main`, and `pull_request_target` checks run on `llm-box`.
- Kept `x86_64-unknown-linux-gnu` and `publish` on `ubuntu-24.04` because `llm-box-ci` is arm64-only and `publish` holds `contents: write`.

## 0.285.5 — 2026-12-18

- refactor(reviewerd): wire multi-track review panel and shared session transport (#1768) ([46d7210](https://github.com/vulcancodehq/foreman/commit/46d7210a6ec62243eac5c9500f930f67de5f4928)).

## 0.285.4 — 2026-12-18

- refactor(host-config): centralize host discovery and harness behavior (#1767) ([5f2a7d4](https://github.com/vulcancodehq/foreman/commit/5f2a7d4aa75b5d4677aa6e184b9b4682b451bd58)).
- fix(verification): carry typed gates through PR check events (#1766) ([6c5d3a8](https://github.com/vulcancodehq/foreman/commit/6c5d3a858893b065f71e28f7ad5d9d2241c45210)).

## 0.285.3 — 2026-12-18

- chore(tests): share E2E fixtures, harden workflow readiness, and remove test narration (#1765) ([2a38478](https://github.com/vulcancodehq/foreman/commit/2a38478df008f3ef402977aaadfb6f8677ad0ffb)).
- refactor(host-config): invert ipc dependency and share model catalogue and RPC DTOs (#1764) ([d7cc1ba](https://github.com/vulcancodehq/foreman/commit/d7cc1baabde017d90b3fa21dc4772679a02cbf93)).

## 0.285.2 — 2026-12-18

- fix(security): harden capability handling, elevated installs, and peer auth (#1763) ([55b4a6c](https://github.com/vulcancodehq/foreman/commit/55b4a6c4abea35b8527e7d0ccaedb47ae1eecd64)).

## 0.285.1 — 2026-12-18

- fix(contract): align v2 command schemas and harden verification (#1762) ([6a659fc](https://github.com/vulcancodehq/foreman/commit/6a659fc61bbcbae4ffe7789c256b9ee5c491b487)).
- fix(supervision): correct notice auto-ack, watch monitoring, and design refresh (#1761) ([8307d95](https://github.com/vulcancodehq/foreman/commit/8307d95f1b198dc35ca6a2eeacf550fa8bdf11e3)).

## 0.285.0 — 2026-12-18

- feat(events): emit lane stall, overdue, queued-launch, and sidecar watch events (#1760) ([3f897d5](https://github.com/vulcancodehq/foreman/commit/3f897d539fefee88cd4b800c8a3198b64688f3cd)).

## 0.284.0 — 2026-12-18

- feat(planner,supervision): add spec\_hash staleness detection and persist lane skill (#1759) ([6259bd2](https://github.com/vulcancodehq/foreman/commit/6259bd27ba3fb115c0ccbba5bf8eaa0814da193f)).

## 0.283.0 — 2026-12-18

- feat(events): promote v2 watch-event schema, 3-link parity check, and atomic webhook/sync transitions (#1758) ([8a07d30](https://github.com/vulcancodehq/foreman/commit/8a07d30c68884303cf78ec7036c50ee4461342e7)).

## 0.282.0 — 2026-12-18

- feat(doctor,supervision): add doctor health probes and zero-subprocess CPU load governor (#1757) ([277f9c9](https://github.com/vulcancodehq/foreman/commit/277f9c9fd9b58dc9c7353969ce546ea783256e3b)).

## 0.281.2 — 2026-12-18

- fix(cli,refine): parse context --args-file, preserve refine provenance, and fix visual validation (#1756) ([0bc21a7](https://github.com/vulcancodehq/foreman/commit/0bc21a70309431b7ae81d43338d426fd6e55ec8a)).

## 0.281.1 — 2026-12-18

- fix(supervision): align event cursor, deliver \_global events, surface failed launches and auto-ack notices (#1755) ([19425cc](https://github.com/vulcancodehq/foreman/commit/19425cc68f975842ebb11e020d4fb49c8ddad967)).

## 0.281.0 — 2026-12-18

- feat(coordinator): cut coordinator context overhead across skills, refine, and daemon RPCs (#1754) ([70ecef5](https://github.com/vulcancodehq/foreman/commit/70ecef573c8857a9ba6b242894f0ac23a47f73e2)).

## 0.280.18 — 2026-12-18

- refactor(rust): enforce zero strict clippy debt workspace-wide (#1753) ([ee20e73](https://github.com/vulcancodehq/foreman/commit/ee20e732ee6f30fb5f7c67a687bfb26daa580d25)).
- refactor(tooling): burn down Oxlint debt and clean script and test comments (#1752) ([e79f1a2](https://github.com/vulcancodehq/foreman/commit/e79f1a2a53188a008dd5cf99698da72058506290)).
- fix(packaging): sync foreman-roles-helper version in Cargo.lock (#1751) ([8880d16](https://github.com/vulcancodehq/foreman/commit/8880d162452d4f74e3d9dc4e4708f16077ddec99)).
- refactor(foreman-cli): split commands and extract the roles helper (#1750) ([f8a13cb](https://github.com/vulcancodehq/foreman/commit/f8a13cbe640513e1ca4b4542ea1dd65918d0479c)).

## 0.280.17 — 2026-12-18

- refactor(crates): eliminate strict clippy debt across shared libraries (#1749) ([a94edc3](https://github.com/vulcancodehq/foreman/commit/a94edc394ddb324c50046b064cb4e45465ed9480)).

## 0.280.16 — 2026-12-18

- refactor(daemons): retire compatibility shims and eliminate strict clippy debt (#1748) ([8e7230c](https://github.com/vulcancodehq/foreman/commit/8e7230c85b9d39a2185ef4cc53eaa4d61a2777bf)).

## 0.280.15 — 2026-12-18

- refactor(qa,diagd): share verification gates and diagnostic daemon primitives (#1747) ([135b955](https://github.com/vulcancodehq/foreman/commit/135b9550b1798a1464582ca9a6c5cedb024c32fc)).
- refactor(sidecars): share daemon startup and isolate reviewer tracks (#1746) ([82529d7](https://github.com/vulcancodehq/foreman/commit/82529d7bfd77dd1c45ea9ab12ae8dd23cd3f50f2)).
- refactor(pair-cli): split local commands and evaluate shared gates (#1745) ([e9d4c01](https://github.com/vulcancodehq/foreman/commit/e9d4c01b93a0f8b607f9bde6478b16c083685ab6)).

## 0.280.14 — 2026-12-18

- refactor(foremand): split tracker body planning and writes (#1744) ([e099d4e](https://github.com/vulcancodehq/foreman/commit/e099d4e3a8638f4c0039c3db6548e401ff75f196)).
- refactor(foremand): unify tracker ingress and split repository operations (#1743) ([7610daa](https://github.com/vulcancodehq/foreman/commit/7610daadbf2169c9fc44ab7eeb0d1e0b159c1118)).
- fix(foremand): split refinement and measurement handlers and harden validation (#1742) ([89012bf](https://github.com/vulcancodehq/foreman/commit/89012bf67668240a7c2a0facf5556bd8c06d6e8d)).

## 0.280.13 — 2026-12-18

- refactor(foremand): split admin handlers and unify authority receipts (#1741) ([f3d7873](https://github.com/vulcancodehq/foreman/commit/f3d78736b7b3e46510aa80224c58e4aa9d52d896)).

## 0.280.12 — 2026-12-18

- refactor(foremand): share RPC dispatch and type GitHub tracker responses (#1740) ([2ce6924](https://github.com/vulcancodehq/foreman/commit/2ce6924fdab9d00acda754016bb601d2cfdad926)).

## 0.280.11 — 2026-12-18

- refactor(foremand): split lane lifecycle and bound shutdown (#1739) ([4710968](https://github.com/vulcancodehq/foreman/commit/4710968415f9458ec3c4f92d41a51a2c9a2107ef)).

## 0.280.10 — 2026-12-18

- refactor(foremand): split daemon services and tighten pressure admission (#1738) ([5eafa49](https://github.com/vulcancodehq/foreman/commit/5eafa49dcf001980287bfd285f42d76960a32a9f)).
- refactor(foremand): split RPC handling and simplify the native harness (#1737) ([7cdbbb9](https://github.com/vulcancodehq/foreman/commit/7cdbbb916a56310b4862142bc9c14b3996de366b)).

## 0.280.9 — 2026-12-18

- refactor(foremand): commit lane transitions and reuse launch snapshots (#1736) ([0f9b4d0](https://github.com/vulcancodehq/foreman/commit/0f9b4d06498aa7d60abd09468a7f4f3a3b44b9ab)).

## 0.280.8 — 2026-12-18

- refactor(foremand): consolidate lane workspace operations (#1735) ([c989128](https://github.com/vulcancodehq/foreman/commit/c9891284e2e6e16dfe53103783ce448af918c2fc)).

## 0.280.7 — 2026-12-18

- refactor(harness): share implementer drivers and report subprocess truncation (#1734) ([5ed44e1](https://github.com/vulcancodehq/foreman/commit/5ed44e16206968adaad8310c84dbac69bce51bf8)).

## 0.280.6 — 2026-12-18

- refactor(harness): share read-only review and vision drivers (#1733) ([793914c](https://github.com/vulcancodehq/foreman/commit/793914ca191b3eb453ea8c3c2645e20ab9af9384)).

## 0.280.5 — 2026-12-18

- refactor(runtime): harden process ownership and add session transport (#1732) ([472e62e](https://github.com/vulcancodehq/foreman/commit/472e62edd991d9a5ffe7ec3cb717efc7ee253fe3)).
- refactor(ipc): use safe Unix primitives for socket IPC (#1731) ([74462e7](https://github.com/vulcancodehq/foreman/commit/74462e79ca3253c1c9a6e0728caa6b61b6d0f7a2)).

## 0.280.4 — 2026-12-18

- refactor(contract): share pure performance and issue rules (#1730) ([d3293bb](https://github.com/vulcancodehq/foreman/commit/d3293bb7846f69d1e10f8f640f8a0c79399e800e)).

## 0.280.3 — 2026-12-18

- refactor(config): share Pair configuration across Pair and Foreman (#1729) ([d8703bb](https://github.com/vulcancodehq/foreman/commit/d8703bb958b7b598205c2aac8bda208560c0bf24)).
- refactor(git): share bounded Git execution and harden cancellation (#1728) ([2bfca04](https://github.com/vulcancodehq/foreman/commit/2bfca0414c0c00e7ba579cfbaa08c7bcb535a6a1)).
- refactor(github): harden pagination, caching, and mutation pacing (#1727) ([a6bab0d](https://github.com/vulcancodehq/foreman/commit/a6bab0d2632ba77aec1a060c3e27bbf77159b752)).

## 0.280.2 — 2026-12-18

- refactor(contract): share verification and goal resolution primitives (#1726) ([73ef3d1](https://github.com/vulcancodehq/foreman/commit/73ef3d1bbc00811c38e1094b25daa8072afcf152)).
- refactor(config): add the shared host configuration crate (#1725) ([dda22cb](https://github.com/vulcancodehq/foreman/commit/dda22cb355b036a872c0147c843eba0d79471d4f)).

## 0.280.1 — 2026-12-18

- refactor(sidecars): retire unwired RPCs (#1724) ([19b362a](https://github.com/vulcancodehq/foreman/commit/19b362aae11885198f97c1069e3acba7ff29b057)).

## 0.280.0 — 2026-12-18

- refactor(crates)!: remove test-only APIs from production builds (#1723) ([6842505](https://github.com/vulcancodehq/foreman/commit/68425050ee88e944fe09eb9fe1c143133471f92b)).

## 0.279.13 — 2026-12-17

- refactor(bench): share soak fixtures and move rate-limit stress coverage (#1722) ([975d04e](https://github.com/vulcancodehq/foreman/commit/975d04e3f287a0c066a81a6f024f83228736bf35)).

## 0.279.12 — 2026-12-17

- refactor(protocol): share wire enums and response types (#1721) ([59eb820](https://github.com/vulcancodehq/foreman/commit/59eb820118754f103aea1c68011eb813a2d1861c)).

## 0.279.11 — 2026-12-17

- refactor(store): prune dead Store methods, fix governance/index bugs, and export sql helpers (#1720) ([51c9ed1](https://github.com/vulcancodehq/foreman/commit/51c9ed16c2cc7fe09b3f7e20bbe9a7b47adce5d3)).

## 0.279.10 — 2026-12-17

- chore(lint): codify code comment policy and ratchet Rust suppressions and fossils (#1719) ([2898441](https://github.com/vulcancodehq/foreman/commit/28984418039a382c361f00594af8848a1a76c9ae)).

## 0.279.9 — 2026-12-17

- chore(workflow): enforce receipt segment validation and clean comments (#1718) ([6dec293](https://github.com/vulcancodehq/foreman/commit/6dec293bd56b9692155052f480eac962f1edd669)).

## 0.279.8 — 2026-12-17

- refactor(test): consolidate broker, store, and RPC test harnesses (#1717) ([e5085bd](https://github.com/vulcancodehq/foreman/commit/e5085bd769503af5dcea27ff09f4d445791007d3)).

## 0.279.7 — 2026-12-17

- refactor(test): consolidate TrackerWriteClient mocks into foremand test\_support (#1716) ([b6a68e0](https://github.com/vulcancodehq/foreman/commit/b6a68e0be96504f03693be53aa2e3d8de51b882a)).

## 0.279.6 — 2026-12-17

- refactor(e2e): extract foreman-cli daemon E2E suites into foreman-e2e (#1715) ([93b15e8](https://github.com/vulcancodehq/foreman/commit/93b15e895744aa99cdbad540a2148d846fb1559b)).

## 0.279.5 — 2026-12-17

- refactor(e2e): extract pair-cli multi-daemon suites into foreman-e2e (#1714) ([485d822](https://github.com/vulcancodehq/foreman/commit/485d8225997ee05096a330babde3a7ae31ad31ef)).

## 0.279.4 — 2026-12-17

- fix(ipc,tests): release IPC permits before close, add proc test helpers, and remove flaky test races (#1713) ([dc8872d](https://github.com/vulcancodehq/foreman/commit/dc8872d72551327954673d38af81bd15aaa85399)).

## 0.279.3 — 2026-12-17

- refactor(cli,runtime): expose CLI lib seams and un-gate POSIX username validation (#1712) ([983d987](https://github.com/vulcancodehq/foreman/commit/983d987a1e63b44037dd3471cdfeca28687c5473)).

## 0.279.2 — 2026-12-17

- fix(supervision): fix launchd ProcessType/PATH, kqueue P\_SUGID, and sudo kill env (#1711) ([c023df8](https://github.com/vulcancodehq/foreman/commit/c023df8e1eaf140fc8bcc3d1b6241e6e32ad0603)).
- fix(cli): make foreman exec signal-safe, heartbeat-enforcing, and output-capped (#1709) ([428921e](https://github.com/vulcancodehq/foreman/commit/428921e1f91597ab7b484c63c2a52e0d5dc18833)).
- chore(rust): add clippy ratchet, CI invariant gates, and Cargo dep hygiene (#1708) ([ede0824](https://github.com/vulcancodehq/foreman/commit/ede082432191516de8e2ee9aa3df3f69676bf583)).
- fix(security): harden RPC debug redaction, peer UID checks, config policy, and revocation fail-closed (#1707) ([5b8b400](https://github.com/vulcancodehq/foreman/commit/5b8b400c2d802d8d221a5cec692a67ef83a2940c)).
- fix(sidecars): harden brokerd ping/mlock, relayd headers/O(N) scan/validation, and reviewerd error handling (#1706) ([024aa4b](https://github.com/vulcancodehq/foreman/commit/024aa4b21bd310a2253b6cbf0560437ac2425612)).

## 0.279.1 — 2026-12-17

### fix(upgrade): install the release's Pair plugins for lane accounts

#### What changed

`foreman upgrade` now updates the Pair plugins of each lane account that `foremand` reports, on each host it can start the way `foremand` launches lanes, with the `harness_commands` and lane `PATH` that `foremand` status now reports. It verifies your copy of the release and copies it afresh to `/Users/Shared/vulcancode/releases/<version>/`, which lane accounts can read, after checking that no other account can change that directory chain. Before it changes anything, it checks that no other account can change the release in `--releases-dir` that it will run. As each account, it compares the plugin files each host loads with the release digests, and where they differ it runs the release's `install.mjs plan` and its commands. A failed account or host gets its own step with a fix for its cause that quotes the failing command for the shell, and makes the upgrade exit `2`; the rest are still updated. A missing primary account fails, and a missing routed account is skipped. Running it again on the installed version repairs a lane account that is behind, without `--force`. `--check` and `--dry-run` list the lane steps without changing anything. The upgrade records the result, and the new `foreman doctor` check `plugins/lane_pair` reads that record.

#### Why

The Rust upgrade refreshed only the calling user's plugins, so lanes kept reading Pair from an old release and followed outdated review rules while `foreman doctor` reported nothing.

#### Decisions

- Compare the plugin's file digests with your copy of the release rather than the Pair version, which stays the same across releases. Only regular files are hashed, and each lane command stops after 120 seconds. Codex is listed with `--marketplace vulcancode-local` so the listing never waits for its remote catalog.
- Trust `--releases-dir` by ownership and mode rather than by where it is: every directory down to `<releases-dir>/<version>/`, and everything in a distribution already there, must be owned by you or root, writable only by its owner and not a symlink. The same goes for the earlier release passed as `--previous`: yours before anything changes, and for a lane only a release in the shared tree, so nothing a lane account registers elsewhere is verified or traversed. That refuses a link out of the shared tree, a planted or writable version directory or installer and a tree another account owns, with no special case for the shared tree, and an upgrade with no lane accounts never looks at the shared tree. The check changes nothing, runs before any binary is replaced, and creates a missing version directory `0700`; only the lane copy is created or widened.
- `--previous` comes from the release the account's marketplace is registered from, not from the shared directory.
- `foreman doctor` reads the record instead of running commands as each lane account, keeping it free of `sudo` and child processes; `foreman upgrade --check` checks the lane accounts live.
- A failed lane switch is reported with its rollback commands, as for your own plugins, and is not rolled back automatically.

## 0.279.0 — 2026-12-17

### feat(reviewerd): split the first review of a large or complex PR

#### What changed

`foreman-reviewerd` reads `review_mode` (`single`, `split` or `auto`, default `single`) and `split_min_lines` (default null) from root-owned `/etc/pair/reviewerd.json` only. The first review of the whole PR in a loop selects its mode: `single` and `split` force it; under `auto`, a human `complexity: high` or `complexity: xhigh` label splits it, `complexity: low` or `complexity: medium` keeps it single, a docs-only PR stays single, and otherwise the PR splits when its additions plus deletions reach `split_min_lines`. Later rounds and follow-up, CI-fix, rebase and discussion jobs run single.

A split review runs correctness, security and compatibility reviewers on the same head in parallel, each in its own copy-on-write workspace, then a verifier only when they report candidate findings. The PR gets one review whose verdict follows the findings' severities. Cancelling the job stops every session.

The review-mode line names the mode and its reason, such as `Review mode: split (900 changed lines, threshold 600).` or `Review mode: split (human complexity: high label).` `pair result --json` shows `review_mode` and, for a split review, the verifier's `verification` of each candidate.

#### Why

The founder's Pair config sets `review_mode: auto` and `split_min_lines: 600`, but the Rust reviewer reviewed every PR with one reviewer and no longer said why (#1670).

#### Decisions

- Labels come from the PR read that starts the review. The docs-only rule has Git match every changed path against it, so neither the reviewer's diff nor the number of changed files limits it.
- A whole review now needs Git's count of its changed lines; a failure to count fails the job instead of dropping the line.
- A review records its mode in its job before any session starts. When the PR's latest review went stale, its next review with the same scope keeps that mode and reason, as the TypeScript reviewer did, even when a `new_loop` retry starts another loop. `new_loop` refuses a `loop_id`, so a new loop always selects afresh.
- The verifier answers the rubric's object plus `verification`. Its verdict is ignored, as a single reviewer's is, and its session becomes the round's, so a discussion resumes it.
- The summary starts by naming a concern reviewer that failed, so shortening it for GitHub cannot drop the note. The job fails only when all three fail or the verifier does. Neither the review nor the job's error shows a reviewer's error message, which can quote the backend's stderr: a failed job gives only the error codes.
- The three concern reviewers run under the job's one concurrency permit.

## 0.278.2 — 2026-12-17

### fix(pair): keep the pair config test independent of the host's system layer

#### What changed

Debug builds of `pair` read the system config layer from `PAIR_TEST_SYSTEM_CONFIG` when it is set, and accept a file there that the current user owns. Release builds compile the override out and read only the root-owned `/etc/pair/config.json`. The `pair` local-helper integration tests point every run at a missing system layer. The config test adds a case where a system layer's `implementer_effort` refuses an incompatible `pair config set`.

#### Why

`pair_config_show_get_set_unset_atomic_0600_and_rejections` read the host's `/etc/pair/config.json`. On a Mac whose file sets `implementer_effort: xhigh`, the test's valid `set implementer_model=gemini-4-carbon` was refused. So `cargo test --workspace` failed on that Mac and passed in CI.

#### Decisions

- Only `debug_assertions` builds compile the override, so no account can redirect a released binary.
- Under the override the file can be owned by the current user, because a test cannot create a root-owned file. This lets the test check that `pair config set` validates against the system layer.

## 0.278.1 — 2026-12-17

### build(cargo): shrink dev and test target directories

#### What changed

Dev and test builds of workspace crates keep only line tables, and third-party dependencies build without debug information. Panic backtraces still report files and lines. Each crate with several Rust integration test files now links them into one `tests/integration` executable, with each former file kept as a module. The workspace links 16 integration test executables instead of 49. On macOS, a fresh `cargo test --locked --workspace --no-run` target directory shrank from 8.7 GiB to 4.8 GiB: the profile change saved 2.1 GiB and the consolidation 1.6 GiB.

#### Why

Every checkout and worktree held about 9 GiB of debug and test artifacts. Most of it was full debug information for every dependency and one statically linked executable per test file.

#### Decisions

Run one former test file with `cargo test -p <crate> --test integration <suite>::`. The filter matches substrings, so `foreman-cli`'s `cli.rs` became `offline_cli.rs`: `cli::` also selected every `*_cli` suite. Crates that had a single integration test file keep it unchanged. `profile.test` inherits the `profile.dev` settings, so it has no section of its own. The suites now share a process; none of them changes environment variables, the current directory, the umask or other process-wide state.

## 0.278.0 — 2026-12-17

### feat(cli): add a root-owned roles file and a validated foreman roles command

#### What changed

`foreman roles show` prints the model, effort and harness of the implementer, designer, reviewer and Visual QA roles from `/etc/foreman/roles.json`. `foreman roles set` validates a role's model and effort against the model catalogue, then writes the file through a new root helper, `foreman-roles-helper`, run with `sudo -n`. The helper ships as the share asset `share/foreman/libexec/foreman-roles-helper`. `foreman_ipc::roles` holds the role rules and the one reader that foremand, foreman-reviewerd and foreman-qad will share. No component reads the file yet.

#### Why

Role selection was spread over up to eight files with three naming schemes. One root-owned file, written only through a validated helper, keeps lanes, the reviewer and the QA account out and gives the founder one command.

#### Decisions

The request and reply of the helper live in `foreman_ipc::roles` beside the reader, so the CLI and the helper share one definition. The helper reads the existing file through the shared reader while it holds the lock on the pinned `/etc/foreman` descriptor; it writes and renames relative to that descriptor. A failed directory sync after the rename still reports the write, because the file has already changed.

## 0.277.10 — 2026-12-17

### fix(foremand): pass lanes their own model credential

#### What changed

`foremand` checks the lane account's `model-env.json` as the lane user at each launch and resume, and the lane reads the file again as itself when it starts, adding only the credentials its model needs. A primary Claude lane gets its own Claude token, and a routed OpenRouter lane gets the route key under the name its harness reads. The values never pass through `foremand`. An unsafe file, or a routed file that sets anything besides the route key, refuses the launch and names the file.

A Claude, Codex or Antigravity lane that stops because its account has no login records `not_logged_in: exited(1)` and does not count toward the automatic attempt limit, unless an earlier run already spent that attempt. A restart while a resume prepares keeps that exemption.

#### Why

The Rust `foremand` never read the credential file that setup documents, so every Claude lane on an account without a stored login exited within seconds and spent an attempt.

#### Decisions

- The check happens in the lane-side command that already writes the launcher file, so a launch runs no extra `sudo` and `foremand` needs no access to lane homes. That check refuses a bad file before any process exists, and the lane adds the values itself when it starts.
- A missing file is allowed on the primary account, because Codex and Antigravity keep their own logins there. A routed lane without its key is refused, because it has no other login.

## 0.277.9 — 2026-12-17

### fix(reviewerd): post reviews with graded severities and without finding IDs

#### What changed

Findings use the severities `blocker` (P0), `high` (P1), `medium` (P2) and `low` (P3). The daemon sets the verdict from them: changes requested for any `medium` or more severe finding, a comment for `low` ones alone, an approval without findings. Rounds stored earlier read `blocking` as `high` and `advisory` or `question` as `low`.

Finding headers show the severity and title without an ID, and a divergence reads `Divergence from filed intent: <title>`. An inline comment starts with a hidden `<!-- pair-finding:<id> -->` marker, which replies use to find the thread; comments from v0.277.5 to v0.277.7 are still found by their visible ID.

A review of the whole PR states `Review mode: single (<n> changed lines).`, counted with rename detection as GitHub counts them. Reviews and closing approvals no longer list earlier findings. A later round replies on GitHub only to findings that the implementer last disputed or deferred, and a reply outside its thread names the finding by its title.

#### Why

The founder's review of #1656 with v0.277.7 found a recap of every earlier finding, finding IDs in headers, no review-mode line, a severity scale they did not choose, and one PR comment per fixed finding (#1666).

#### Decisions

- The model still returns a verdict, but the posted one follows the findings alone.
- A finding raised again keeps at least its earlier severity, and a divergence is at least `medium`.
- The review-mode line names no threshold, because the Rust daemon has no split reviewers.

## 0.277.8 — 2026-12-17

- fix(ipc): release the socket lock when its guard drops (#1665) ([ac0283f](https://github.com/vulcancodehq/foreman/commit/ac0283fd1199ec0994d2ae26f5dbb6d694b4ffdd)).

## 0.277.7 — 2026-12-16

### fix(reviewerd): answer each decision in its finding's thread

#### What changed

- Each reviewer decision on an earlier finding, from a later round or a discussion, is posted as a reply in the finding's inline thread, or as a PR comment when the finding has none.
- `pending_replies` in the result names each decision that could not be posted, with the error. The daemon tries again after the PR's next job and when it starts.
- A review that fails after it was posted still reports its findings and decisions.

#### Why

The author could not see on GitHub why a finding was closed or kept.

#### Decisions

- A job's outcome is stored before its replies are posted, so a failed reply cannot change a verdict or lose an approval. Cancelling the job or not waiting for it does not stop a reply either.
- Pending replies are stored with the decision, in the job's result. The database needs no migration.
- Each comment carries a hidden marker with the decision's random ID, which nobody can know before the comment exists. Before it repeats an attempt that had no clear answer, the daemon looks for that marker, so a lost answer or a restart does not cause a second comment.
- A finding that is raised again gets no reply, because its new comment names the earlier one.

## 0.277.6 — 2026-12-16

### fix(reviewerd): tell the implementer the next step and approve a settled discussion

#### What changed

- The result of a finished review or discussion has a `loop` object with `next`, `reason`, the round budget and the findings that the decision is about. `pair wait --json` and `pair result --json` print it.
- When a discussion settles the last open finding, the daemon posts an approving review and a successful `Pair review` check at the reviewed head. `pair merge-plan` accepts that approval, CI-fix and rebase reviews can build on it, and it spends no round.
- A discussion that fails after the reviewer answered still reports the reviewer's decision.
- `pair discuss` refuses a finding that is no longer open in the latest round of the PR's current loop.
- `pair respond` is refused while a review or discussion of the PR runs, because the reviewer would not see the response.
- The Pair documentation no longer promises rulings that settle a repeated divergence, or an extra round after one.

#### Why

The Rust reviewer left lanes to guess the next step, and a settled discussion needed another review round before the PR could merge.

#### Decisions

- The daemon decides once, when the job finishes, so an earlier job keeps its own answer.
- `loop.rounds_left` is new. Round numbers also count failed jobs and approving CI-fix and rebase reviews, so they cannot say whether another review is allowed.
- The closing approval is recorded on its discussion job. The round keeps its own verdict, and the database needs no migration.
- An older advisory finding that a later review left out does not block a closing approval, as it does not block an approving review.

## 0.277.5 — 2026-12-16

### fix(reviewerd): carry findings through the review loop and narrow scoped reviews

#### What changed

A later review round gets the loop's earlier findings, the recorded responses and discussion outcomes, and the changes since the last reviewed head. The reviewer closes each open finding or raises it again. The posted review and `pair result` list the closed ones in `resolutions`, and a raised finding names the earlier one in `previous`.

CI-fix reviews see only the commits after the approved head. Rebase reviews see the unchanged PR diff and the base changes. Discussions ask about one finding, resume the Codex session of the round, and start a fresh session with the diff and the finding's history when that session is unavailable.

#### Why

The Rust reviewer forgot its earlier findings between rounds, reviewed the whole PR again for a CI fix or rebase, and never captured a Codex session. A CI fix after an approval in the last round was refused.

#### Decisions

- An open blocking finding that the reviewer leaves out is carried into the new round, so silence cannot approve it. An approval settles every earlier finding.
- CI-fix and rebase reviews need an approval as the loop's latest review. The daemon checks the Git history itself: a CI fix only adds commits to the approved head on the same merge base, and replaying the approved change onto the new merge base gives exactly the rebased head. Otherwise the job fails with `scope_mismatch`.
- A round is recorded before its review is posted, so a failed or interrupted publication cannot lose blocking findings that the author may have seen. Its approval does not count.
- An older loop cannot be continued once a later loop has reviewed the PR.
- Approving CI-fix and rebase reviews do not spend a round. A loop allows two CI-fix and three rebase reviews.
- Later rounds start a fresh session with the recorded history. Only discussions resume one.
- Stored rounds and results from earlier versions stay readable, and there is no migration.

## 0.277.4 — 2026-12-16

### fix(reviewerd): review against the rubric and the PR's stated intent

#### What changed

`foreman-reviewerd` sends every review the packaged rubric, the PR title and description, and each linked closing issue with its filed Goal and Done when and its parent Goal. Text from the PR, its issues and the caller is delimited as data. The posted review names the context it included. When the diff is cut, the reviewer is told.

Findings carry a `category` (`defect` or `divergence`), and the daemon numbers them `<round>.<index>`. A divergence is always blocking, a review with a blocking finding never approves, and a `comment` without findings becomes `approve`.

#### Why

The Rust reviewer saw only the diff and PR metadata, so it judged severity by itself and missed unmet acceptance criteria.

#### Decisions

- The rubric is built into the daemon. It cannot come from a PR, always matches the output schema, and needs no installation step. `AGENTS.md` records this exception to the `packages/` import rule.
- The rubric uses the daemon's severities and field names. `category` is the only new finding field.
- Codex no longer loads `AGENTS.md` or `AGENTS.override.md` from the PR checkout by itself, because a PR could add instructions for its own reviewer.
- A linked issue that the reviewer App cannot read does not stop the review; the posted review counts it. Any other GitHub failure fails the job without using a round.

## 0.277.3 — 2026-12-16

- fix(reviewerd): require structured output and restore inline review comments (#1658) ([20e4e04](https://github.com/vulcancodehq/foreman/commit/20e4e0415020aa24151083f7d8fa7f183aa1fda8)).

## 0.277.2 — 2026-12-16

- refactor(foremand): harden workspace access and restricted reclaim (#1654) ([4eb97e6](https://github.com/vulcancodehq/foreman/commit/4eb97e6c37b85d918faafe757bf3308a0c60e919)).

## 0.277.1 — 2026-12-16

- fix(foremand): activate spawned lanes atomically and harden rollback supervision (#1653) ([53a75c6](https://github.com/vulcancodehq/foreman/commit/53a75c63ae4f55574035e4b3fa1a861388fdced1)).

## 0.277.0 — 2026-12-16

### feat(foremand): refresh control-plane GitHub App installation tokens

#### What changed

With a control-plane App configured in the broker, `foremand` uses installation tokens scoped to each owner’s allowlisted repositories for sync, tracker writes, check runs and HTTPS mirrors. It refreshes credentials before expiry and retries a rejected API or HTTPS Git credential once. The broker requests Contents write for auto-merge and supports an optional organization Projects grant.

#### Why

A static installation token expires after an hour. A personal token cannot publish performance check runs as the App.

#### Decisions

Only the founder UID can request these tokens. The broker keeps the key and selects the installation and permissions. An explicit `FOREMAN_GITHUB_TOKEN` continues to take precedence.

## 0.276.16 — 2026-12-16

### fix(foremand): serve requests during startup GitHub sync

#### What changed

After lane recovery and revocation retries, foremand serves founder, lane and webhook requests while it syncs registered repositories. Launch and bootstrap wait for their own repository to finish syncing or report a failure.

#### Why

A slow GitHub sync could cause post-upgrade doctor probes to time out and leave recovered lanes and webhook deliveries waiting.

#### Decisions

Foremand records the pending repositories before accepting requests and runs startup sync before periodic catch-up in the same background task. Each repository sync runs in its own task so a failure or panic releases admission for that repository and lets the sweep continue. Waiting requests preserve subsequent frames on the same connection.

## 0.276.15 — 2026-12-16

### fix(foremand): surface missing GitHub sync token in doctor and repository-level goal errors

#### What changed

`foremand` warns at startup when it has no GitHub sync client. `foreman status --json` exposes `github_sync_configured`, and `foreman doctor` fails `github_sync` with token setup instructions. When all issues lack relation data, goal errors identify the repository.

#### Why

Webhooks could populate part of the tracker while sync was disabled. A scoped goal then blamed the first issue in the snapshot, even when it was unrelated to the requested epic.

#### Decisions

Keep webhook handling and lane supervision running. Doctor reuses the status response and warns when an older daemon omits the optional field. Partially incomplete snapshots retain the issue-specific error.

## 0.276.14 — 2026-12-16

### fix(doctor): validate Tailscale Funnel webhook proxy target and document GitHub webhook setup

#### What changed

`foreman doctor` warns when the Funnel webhook handler points to the wrong target or the target is unreadable. It prints a repair command using the listener address. Setup now covers Foreman App subscriptions, delivery verification and duplicate hooks.

#### Why

Tailscale strips the mount path before forwarding. The old command sent deliveries to `POST /`, where `foremand` returned 404 even though doctor passed the route.

#### Decisions

Check the exact bind address and receiver path in both JSON and text output. A warning makes `foreman doctor --strict` exit 1 while keeping webhooks optional.

### fix(foremand): use last_sync_at as delta sync watermark instead of newest stored row

#### What changed

Delta sync now fetches issues and pull requests using the repository's last completed sync as its starting point. The first sync fetches issues without a time cutoff, even if webhooks have already stored some.

#### Why

A newer webhook could cause pagination to stop before reaching an older change that GitHub had never delivered. A subsequent ETag match could leave that change missing indefinitely.

## 0.276.13 — 2026-12-16

- fix(cli): allow primary-only doctor checks and expose founder-notice --ack (#1646) ([5a8bcf8](https://github.com/vulcancodehq/foreman/commit/5a8bcf8a85886a48f81edfb6ccc8d7feed8abc30)).

## 0.276.12 — 2026-12-16

- fix(foremand): align plan/launch attempt budgets, reconcile goal validation, and refine base matching (#1645) ([df6c5f3](https://github.com/vulcancodehq/foreman/commit/df6c5f364a5718bbd2b615f28cfb265d9a9d4015)).

## 0.276.11 — 2026-12-16

### fix(runtime): unblock restricted lane launch and remove shutdown/BSD safety hazards

#### What changed

Restricted lanes enter their workspace after sudo switches users. Resume checks the workspace as the lane user. Store shutdown drains queued writes even when a caller stops polling a pending write. Upgrade stages share files with the intended permissions on macOS.

#### Why

The founder cannot traverse private lane directories. A parked writer could hold the queue capacity needed for shutdown. BSD `chmod` and `chown` treated a trailing option delimiter as a filename.

#### Decisions

- Run `sudo` from `/` and use `env -C` before optional `TMPDIR` and Seatbelt arguments. Keep direct launches unchanged.
- Require an existing workspace for Git resumes. Allow creation only in directory-only mode.
- Keep waiting writers off the channel until they can enqueue immediately. Shutdown reserves one slot and closes admission to new writes.

## 0.276.10 — 2026-12-16

- fix(foremand): pass chmod's mode after -- in the restricted private file write (#1641) ([127145a](https://github.com/vulcancodehq/foreman/commit/127145a158c660a5ff869096903c65f6c5d28049)).

## 0.276.9 — 2026-12-16

- fix(store): drain writes queued behind shutdown instead of dropping them (#1639) ([5350d1a](https://github.com/vulcancodehq/foreman/commit/5350d1a2a433ce690ff0c35efb696677418f41aa)).

## 0.276.8 — 2026-12-16

- fix(foremand): retire restart-interrupted lanes uncharged when no process was spawned (#1638) ([0c2cbe5](https://github.com/vulcancodehq/foreman/commit/0c2cbe57a9732915eb168007aa3f10474532cbe6)).

## 0.276.7 — 2026-12-16

- fix(foremand): reclaim restricted-user lane workspaces (#1637) ([58bdac9](https://github.com/vulcancodehq/foreman/commit/58bdac9ed6550cf51d54525e6c29a056b6cc8367)).

## 0.276.6 — 2026-12-15

- fix(foremand): skip launch-rollback lanes when retire or resume selects by issue (#1636) ([5787c32](https://github.com/vulcancodehq/foreman/commit/5787c325cd5340ac813e952e986270ff18150e17)).

## 0.276.5 — 2026-12-15

- fix(foremand): quote the lane base in design issue Foreman blocks (#1635) ([85c51bc](https://github.com/vulcancodehq/foreman/commit/85c51bc95329146f31c87cda9dcea1f318af3909)).

## 0.276.4 — 2026-12-15

### fix(foremand): stop charging launches that fail before the lane starts

#### What changed

- A launch that fails before the lane process is created (capability mint, workspace provisioning, private tmpdir or launcher file preparation, or a runtime error raised before the process exists) now leaves its lane `retired` instead of `exited`. The record keeps the failure in `exit_cause`, so `foreman lanes --all` still shows it.
- Launch admission still counts only `exited` lanes, so these failures no longer spend one of the issue's three automatic attempts. A lane whose process was created still ends `exited` and counts, including when the runtime or `foremand` then fails to supervise or record it and kills it.
- The lane runtime reports a spawn failure raised after the process was created (reading its start time, registering its pipes, signal authority or supervision) as a distinct error, so `foremand` can tell it from one raised before.
- The store's retire transition can record an exit cause; without one it keeps the lane's existing cause.
- `foreman verify` now reclaims a workspace that a failed provisioning left behind, because the lane is `retired`. Before, it leaked on the `exited` row.

#### Why

Two launches on 2026-12-15 failed during workspace provisioning and left three `exited` records per issue, so host setup problems alone refused the issues with `attempt limit reached (3/3)` (#1631).

#### Decisions

- A created lane process always counts as an attempt (decision D1 on #1631), so only failures before the process exists are uncharged.
- The never-created lane is retired in the same transaction that records its cause, rather than adding a lane state or parsing exit causes. A retired lane cannot be resumed, which suits a lane whose workspace was already reclaimed.
- Records written before this change stay `exited` and still count.

## 0.276.3 — 2026-12-15

### fix(foremand): admit lanes whose base is the short default-head SHA refine writes

#### What changed

`foreman plan` and launch admission now treat a ready issue as fresh when its `lane.base` is the repository's default-branch head in full or abbreviated to at least seven hex characters, compared case-insensitively. A base that names any other commit keeps the previous behaviour: held with `lane base freshness comparison unavailable`, or stale when a comparison says so.

#### Why

`foreman refine` writes `lane.base` as a seven-character SHA, but the daemon only recognised the full forty-character `default_sha` as fresh. Every issue refined through the daemon was therefore held from `plan` and refused by `launch`.

#### Decisions

- The match lives where the daemon builds its snapshot, which already injects an identical comparison for a base at the default head. Plan, launch admission, stale reasons and `refine` all read that one comparison, so they agree without separate checks.
- `refine` keeps writing short SHAs and no comparisons are fetched for older bases.

## 0.276.2 — 2026-12-15

### fix(foremand): provision restricted lane workspaces on a documented host

#### What changed

- Every `sudo -n -u <lane-user>` command for workspace provisioning, reclaim and trash deletion now runs through `/usr/bin/env`, which the documented `NOPASSWD: SETENV: /usr/bin/env` rule permits.
- The per-account workspace root check uses `lstat`, so it accepts a lane-owned `0700` root that the founder cannot open, without widening it.
- Provisioning asks the lane user whether it can traverse to its account root and read the base tree and mirror. This replaces the mode-bit checks, which ignored ACLs and supplementary groups.
- Under `restricted_users`, `foremand` keeps `mirrors_root` and `bases_root` at mode `0700`. At startup and before each launch it grants each lane user read access through an inherited ACL on the `mirrors/` and `bases/` directories, so code fetched or built later stays readable by the lanes whatever the daemon's umask. The first grant for each lane user also covers every directory and file already present, and a founder-only marker records that it completed.
- `foreman status --json` reports `workspaces_dir` and `lane_users`. `foreman doctor` adds `lane_root_access`, which fails when a lane user cannot traverse to `workspaces_dir` or read `mirrors_dir`, `bases_dir` or the `mirrors/` and `bases/` directories below them.
- Under `restricted_users`, `foremand` refuses a configuration whose `workspaces_root`, `trash_root` or `lane_socket_path` directory sits inside `mirrors_root` or `bases_root`, because those roots are now founder-only.
- `docs/setup.md` says where the shared roots must live and gives the step that creates the per-account workspace roots.

#### Why

On a host set up as `docs/setup.md` describes, workspace provisioning failed before any lane started (#1630). The founder decided that repository code under the shared roots stays readable only by the founder and the lane users, with no per-session founder step.

#### Decisions

- Lane read access comes from an ACL on founder-owned `0700` roots instead of group bits. Every local account shares `staff`, and an inherited ACL does not depend on the daemon's umask or on git's `core.sharedRepository`.
- The root ACL is not inherited, so the founder-only `.auth` directory under `mirrors_root` stays private. Only `mirrors/` and `bases/` carry the inherited grant.
- Content written before the grant is granted once per lane user account by a breadth-first walk that never follows symlinks and grants each directory before reading it, so anything created in a directory later inherits the grant. A founder-only marker in the root, keyed by the lane user's name and uid, is written only after a complete walk. A walk that fails, or sees an entry vanish or one it must skip, is repeated on the next call.
- The per-account workspace roots are created by a documented one-time founder step, because `foremand` cannot create a directory owned by another user.

## 0.276.1 — 2026-12-15

### fix(cli): restore goal selectors on scoped commands, launch and resume

#### What changed

`bootstrap`, `plan`, `refine`, `reconcile`, `handover`, `recovery-prompt`, `launch` and `resume` accept repeatable `--type`, `--priority`, `--label`, `--milestone`, `--issue` and `--under` selectors, or `--goal <path>` with a version 1 goal object. Different dimensions are ANDed and repeated values are ORed. `launch` and `resume` resolve the goal on each call and refuse an issue outside it with exit 1 (`outside_goal`). An invalid or unresolvable goal exits 2.

#### Why

The Rust CLI kept only `--under`, so `/foreman coordinate issues …` could not scope a session and nothing stopped an out-of-goal launch.

#### Decisions

- The foremand RPCs carry one version 1 `goal` object in place of the `under` list, and foremand resolves it with `foreman-contract`'s `resolve_goal`.
- `reconcile` keeps its stored-hierarchy scope for `--under`-only goals; any other goal uses the resolved goal and its recovery members.
- `bootstrap` `scoped_descendants` and handover anchors come from the `under` roots outside a `not`.

## 0.276.0 — 2026-12-15

- feat(events): wake attached Antigravity sessions on event batches (#1614) ([3ab339f](https://github.com/vulcancodehq/foreman/commit/3ab339f2d974498253c15845d99a46e11ccc5964)).

## 0.275.0 — 2026-12-15

- feat(cli): resolve the twelve Foreman entry routes across attached hosts (#1613) ([90012f4](https://github.com/vulcancodehq/foreman/commit/90012f44cd1a021b1a40fe4a1464b7ba300dc96d)).

## 0.274.1 — 2026-12-15

- fix(reviewerd): run Codex reviews in isolated snapshots without Git metadata (#1612) ([721fe10](https://github.com/vulcancodehq/foreman/commit/721fe109bb09666e0fa873973799af5762a74b8f)).

## 0.274.0 — 2026-12-15

- feat(cli): install host-specific Foreman skills and refresh them on upgrade (#1611) ([45e4a47](https://github.com/vulcancodehq/foreman/commit/45e4a4748b4d6a9f4ba965f088f6efea067d24f4)).
- feat(models): support GPT-6.3-Astra for reviewers, implementers and designers (#1610) ([bdc5891](https://github.com/vulcancodehq/foreman/commit/bdc58916740563a7d5c5b8dd59ba83a2dafac183)).

## 0.273.3 — 2026-12-14

- chore(cleanup): prune post-rearchitecture JS/TS leftovers (#1609) ([b36d2c8](https://github.com/vulcancodehq/foreman/commit/b36d2c8378857224c36a22fac05fd461f2f853a4)).

## 0.273.2 — 2026-12-14

- fix(runtime): set target HOME via sudo -H and allow agy projects dir under Seatbelt (#1608) ([8aa8897](https://github.com/vulcancodehq/foreman/commit/8aa889781f5400b18ec04926e50f4f3cd1075959)).

## 0.273.1 — 2026-12-13

- fix(agy): force file-backed token storage and disable auto-update in isolated daemons (#1607) ([4763e5b](https://github.com/vulcancodehq/foreman/commit/4763e5bf154fde67a27987ee5539aefbda978615)).

## 0.273.0 — 2026-12-13

- feat(cli): add Antigravity (agy) support to foreman CLI, skills, and docs (#1605) ([05dc039](https://github.com/vulcancodehq/foreman/commit/05dc039088107027aa7a16d43701e90ad594fd44)).

## 0.272.0 — 2026-12-13

- feat(distribution): add Antigravity (agy) Pair host adapter and distribution pipeline (#1604) ([7155523](https://github.com/vulcancodehq/foreman/commit/715552370a4ae5bcf1fdabf6f5d6161963742ee0)).

## 0.271.0 — 2026-12-13

- feat(foremand): add unified native Rust implementer launcher for claude, codex, and agy (#1603) ([0170c50](https://github.com/vulcancodehq/foreman/commit/0170c502e085902a8f5e84a36f59ba0e468105bf)).

## 0.270.0 — 2026-12-13

- feat(reviewerd): add Antigravity (agy) read-only backend and launchd PATH (#1602) ([2424570](https://github.com/vulcancodehq/foreman/commit/2424570fb97142de7a466cfe7cca534b20f3193d)).

## 0.269.0 — 2026-12-13

- feat(runtime): add Antigravity JSON/stream-json parser and multi-provider broker credentials (#1601) ([7363045](https://github.com/vulcancodehq/foreman/commit/7363045fee0cf9421d3b54434cd5ada7af8a3bf0)).

## 0.268.0 — 2026-12-13

- feat(contract): add shared model catalogue and Antigravity schema support (#1600) ([7d190ee](https://github.com/vulcancodehq/foreman/commit/7d190ee6af52d7c1d6063325fc9b45d9a70c9fc2)).

## 0.267.2 — 2026-12-13

- fix(cli): retry post-restart doctor while restarted daemons bind sockets (#1599) ([1576a7c](https://github.com/vulcancodehq/foreman/commit/1576a7c5eeaf569a98c5a89dffc071f99525d13a)).

## 0.267.1 — 2026-12-13

- chore(test): inject static normal pressure probe in foremand tests (#1598) ([fb25aae](https://github.com/vulcancodehq/foreman/commit/fb25aae56172af294559c4f8dde7f7e792bb4b08)).
- fix(ipc): stamp target peer UID on pre-bound Unix sockets (#1596) ([96fe2ce](https://github.com/vulcancodehq/foreman/commit/96fe2ce812047401369a40bbe77ba71d723ba5fb)).

## 0.267.0 — 2026-12-13

- feat(cli): implement one-command native foreman upgrade (#1595) ([57174f3](https://github.com/vulcancodehq/foreman/commit/57174f376797a700bc448941783614ffc2001dac)).

## 0.266.6 — 2026-12-12

- chore(retire): remove legacy TS CLI and Pair MJS runtime (#1593) ([a535e41](https://github.com/vulcancodehq/foreman/commit/a535e418ddc82bcb5101da2b868680b7f167e9ba)).

## 0.266.5 — 2026-12-12

- chore(packaging): native multi-arch release bundles, Homebrew formula and diagd shim resolution (#1591) ([b2cb30e](https://github.com/vulcancodehq/foreman/commit/b2cb30e6ac69563ef95f546665e8d26d1c17cd4a)).

## 0.266.4 — 2026-12-12

- chore(pair): cut over Pair skills, host adapters, and distribution to native pair CLI (#1590) ([770d911](https://github.com/vulcancodehq/foreman/commit/770d9119ba4fad65a02f24d0f658314d428d609e)).

## 0.266.3 — 2026-12-12

### fix(testing): select direct importers of changed test support

#### What changed

`pnpm test:changed` includes Foreman and Pair tests that directly import changed support files, including Pair fixtures, dynamic literal imports and deleted support paths. Importer selection joins the existing deduplicated test list.

#### Why

Support changes could pass branch checks without running their consumers, leaving regressions to surface on main.

#### Decisions

Read current top-level suite test sources only when support paths change. Resolve only literal relative imports, including reexports, against the importing file; keep selection pure and the existing selector argument compatible.

### fix(testing): select named Pair tests for changed bin modules

#### What changed

`pnpm test:changed` selects the existing `packages/pair/test/pair-<name>.test.mjs` for each changed direct `packages/pair/bin/<name>.mjs` module, including deleted or renamed-away paths. These candidates join the same set as inventory checks and support importers, so each selected test runs once.

#### Why

Pair runtime changes could pass branch checks without running their named regression tests, leaving failures to surface on main.

#### Decisions

Keep the mapping pure and leave missing-test filtering and deduplication in the existing command pipeline. Preserve the Foreman named-test rule and support-importer selection.

## 0.266.2 — 2026-12-09

### fix(testing): select deferred inventory checks for changed inputs

#### What changed

`pnpm test:changed` selects Pair's persisted-field test for `packages/pair/bin/` changes, the skill inventory for `src/commands/` changes, and the coordinator enforcer inventory for `src/lint/rules.ts` changes.

#### Why

Branches could pass their selected tests while omitting inventories that check the changed inputs, allowing failures to reach main.

#### Decisions

Keep the existing prefix table, selection order and deduplication. Broader inventory input declarations remain in #1527.

### fix(planner): accept verification Tasks for goal production resolutions

#### What changed

Goal closure reviews accept production links to verification Tasks carrying the Foreman verification marker, alongside the existing human-verification issues. Tasks closed as not planned and implementation issues without either form remain refused.

#### Why

Goal reviews could not use the tracked production confirmations that Epic reviews already accepted, forcing coordinators to record observations without that link.

#### Decisions

Reuse the existing marker parser and already-read issue bodies. Marker-based resolution does not require complete labels; the human-verification path retains that requirement.

### fix(lint): keep verification leaves exempt after sibling effects close

#### What changed

Human verification leaves remain exempt from `epic-verification-missing` when a native local blocker is a closed sub-issue of the same Epic. The contract now describes how closed sibling references preserve verification ordering.

#### Why

Once effect leaves close, their human verification leaf still waits for a post-release observation. Its own effect wording should not trigger a request for another verifier.

#### Decisions

Use the Epic hierarchy's closed references without fetching closed issue bodies. Unordered human production changes, cross-repository blockers and blockers outside the Epic retain their existing findings. Rule severity, contract version, schemas and the filing finish gate stay unchanged.

## 0.266.1 — 2026-12-09

### fix(pair): require a ruling recorded after a divergence is raised

#### What changed

Pair records linked-issue Decision headings on each review round. A repeated divergence settles only when its reply cites a coordinator or founder heading present in the judging context and absent from the round that raised the finding. Legacy rounds without captured headings hand back.

#### Why

A pre-existing refinement Decision could previously settle a later divergence and pass Pair review without a ruling on that divergence.

#### Decisions

Compare the captured heading sets rather than dates, since rulings and refinement may share a date. Keep the existing extra-round grant and authority-receipt boundary.

### fix(issue-write): close remaining completed-Epic review bypasses

#### What changed

Decision close modes direct finished Epics to completed-Epic closure review. Epic and goal production links refuse verification issues closed as not planned. Completed-Epic reviews refuse a Reviewed date after the command's current UTC date.

#### Why

A completed Epic needs a resolved closure review, and dropping verification does not establish a production outcome.

#### Decisions

Keep empty-Epic decision closures, matching already-closed retries, duplicate verification links and legacy null closure reasons compatible. Read child stateReason in the existing closure query and use the command's injected UTC date.

### fix(lint): exempt ordered human verification leaves from effect wording

#### What changed

An ordered human verification leaf no longer needs another verifier merely because its own wording describes production effects. Its native local blocker must be another open sibling effect leaf of the same Epic.

#### Why

Verification leaves describe the production outcomes they check, so the wording scan reported false positives on filed batches.

#### Decisions

Use the wording-based effect set before applying exemptions, including for verification chains. Unordered human change leaves still need later human verification. Warning severity, contract version, output shape and the filing finish gate stay unchanged.

### fix(issue-write): accept verification Tasks for Epic production resolutions

#### What changed

Completed-Epic closure reviews accept a direct sub-issue identified by the existing `foreman-verification` marker as a production resolution, alongside the existing `needs: human` verification form. Open children and verification Tasks closed as not planned still prevent closure; implementation leaves and shortfall Bugs without the marker do not resolve production items.

#### Why

Verification Tasks filed by `foreman measure open-verification` carry `spec: draft` rather than `needs: human`, so Foreman refused its own tracked confirmations as production evidence.

#### Decisions

Carry required child bodies in the existing bounded closure query and parse identity with `verificationMarker` at the Epic gate. No extra reads or label requirements are added to the marker path. Goal closure reviews retain their current production-link rule.

### fix(testing): select inventory tests for their checked inputs

#### What changed

`pnpm test:changed` selects the coordinator enforcer inventory for `test/` and `src/commands/` changes, the skill inventory for refine prompt changes, and the lane principles, distribution and release inventories for Pair changes.

#### Why

Those inputs could change without running the inventory checks that read them, allowing lane checks to pass before main failed.

#### Decisions

Keep prefix matching and return each selected inventory test once in table order.

## 0.266.0 — 2026-12-09

### feat(planner): track closure reviews for completed goals

#### What changed

Completed scoped plans report whether closed targets still owe closure review, with durable coordinator Decisions carrying reviews and pointers. The coordinator reviews non-Epic goals using the Epic review procedure before reporting completion.

#### Why

Milestone and multi-issue goals previously completed without comparing their combined delivery with filed intent.

#### Decisions

Closed-state evidence is read online in an isolated budget scope; unavailable evidence remains visible without failing plan. Snapshots and the Epic closure gate remain unchanged.

## 0.265.0 — 2026-12-09

### feat(refine): track coordinator-owned coverage after merge

#### What changed

Coverage maps accept `post-merge: coordinator D<n>: <owed work>` when the live Decision is an active, receipted scope amendment of that item. Status lists unresolved coordinator work on closed issues in optional `coordinator_owed` output, until a later coordinator outcome Decision records the result.

#### Why

Work moved to the coordinator after merge needs an honest coverage row and a deterministic read that keeps it visible.

#### Decisions

Reuse the amendment detector and receipt parser. Search closed issues as candidates, then parse their coverage maps. Failed or incomplete searches report unavailable rather than a partial list; resolved issues still count towards GitHub's 1000-result cap.

### fix(pair): resume divergence reviews after coordinator rulings

#### What changed

An answered divergence in the latest recorded round leaves one further review round, including when the original cap was exhausted. A repeated divergence linked to a recorded coordinator or founder ruling is reported as settled and publishes approval, so it no longer blocks the Pair check or Visual QA by itself.

#### Why

A coordinator ruling must leave a bounded route to finish review. Previously an exhausted round budget refused resumption, and repeated ruled divergences handed back indefinitely.

#### Decisions

Keep existing loop and job fields and CI-fix/rebase budgets. Record bounded Decision headings from the full linked issue body before context truncation. Combined Decision metadata stays inside the shared context budget by omitting the oldest headings only when needed. Missing metadata and unlinked repeats continue to block; defect review is unchanged.

## 0.264.0 — 2026-12-09

### fix(coordinator): detect nested and inner-quoted scope amendments

#### What changed

Detect quoted Done-when amendments containing inner quotation marks, Choices bullets under subsections, and dated Decisions at every heading level. Gate coverage maps per row with the enclosing bullet's receipt and report each narrowed item's stated reason in its founder notice. Share quote matching with refinement coverage validation.

Pair treats receipt-authorized narrowed coverage rows as current intent alongside authorized dated Decisions. The contract and command reference describe the same units and notice behavior.

#### Why

The scope-amendment gate missed forms Foreman writes, and coverage-map notices hid the actual narrowing behind the map heading.

#### Decisions

Retain contract version 2, existing schema and rule metadata, receipt syntax, and Decision/non-coverage Choices notice identities. Coverage rows receive independent content digests; unchanged rows are not rechecked when another row changes.

### fix(issue-write): harden completed-Epic closure resolutions

#### What changed

Production closure-review links now require a verification sub-issue labelled `needs: human` with complete label evidence. Future-dated observations are refused using the command's current UTC date. Merged-PR closure refuses Epics, including already-closed Epics. Indented continuation lines remain part of the preceding review item.

#### Why

Implementation leaves and future observations did not establish production verification, and merged-PR closure bypassed the Epic gate. Continuations also caused valid review items to be refused.

#### Decisions

Read child labels in the existing bounded closure query, fail closed on incomplete labels, and use the existing injected clock. Keep review freshness with the coordinator.

### feat(lint): catch mixed siblings and production effect wording

#### What changed

Compare a refined leaf's touches with its draft sibling's named paths. Recognise sentence-bounded deployment outcomes, stored history and production reads when looking for ordered human verification. Keep filing batches unfinished until their three filed-spec warnings are repaired or explicitly accepted by the founder in the session.

#### Why

Mixed refinement states and ordinary production wording bypassed the filed-spec warnings, and a clean error count allowed filing to finish with those warnings unresolved.

#### Decisions

Retain warning severity, contract version 2 and the existing verification-leaf semantics. Lane touches are authoritative for mixed pairs; lane reads and body paths do not participate. Production access detection for agent steps stays unchanged.

### fix(testing): select inventory tests for skill and package changes

#### What changed

`pnpm test:changed` selects the coordinator enforcer, skill and skill-prose inventory tests for changes under `skills/`, and the workspace inventory test for changes under `packages/pair/` or `packages/workflow/`. The inventory triggers include additions, edits and deletions. A pure selection function supplies the path-triggered checks, and the contributor guidance describes the selection.

#### Why

Skill and package changes could pass the pre-push checks while breaking inventory checks on main. Selecting those checks by path catches these failures before merge without adding them to every branch's invariant checks.

## 0.263.0 — 2026-12-09

### feat(issue-write): require resolved Epic closure reviews

#### What changed

Completed-Epic closure requires a recorded review with resolved product findings and production outcomes. Foreman self-improvement observations do not block closure. The coordinator playbook reviews filed intent, leaf interactions, lane findings and production evidence before closing an epic.

#### Why

Closed leaves alone do not establish that the merged epic delivers its filed intent or that lane limitations have been tracked.

#### Decisions

The gate uses the existing issue body and sub-issue read and preserves refusal, JSON and verification-completion semantics. The coordinator runs the private cross-repository replay after merge, as agreed on #1481.

### feat(lint): warn on production checks and unlinked sibling specs

#### What changed

Lint warns when agent specs require production access, an Epic has production effects without an ordered human verification leaf, or interacting siblings do not reference or depend on each other.

#### Why

Filed specs need deterministic checks for production verification ownership and cross-leaf coordination before lanes start work.

#### Decisions

All three checks are warnings over fixed phrases or structural proxies. Production scans exclude limits, dropped choices, non-applicable categories and Done-when coverage maps. Classification and path/symbol overlap live in acyclic helpers, with compatibility exports for existing callers. Contract version 2 and error-only admission gates stay unchanged.

### feat(pair): review filed intent and route divergence to the coordinator

#### What changed

Pair gives reviewers the filed Goal and Done when and the parent epic's Goal. Divergence findings have their own category, fail the review gate, and hand the lane back for a coordinator amendment decision.

#### Why

Refined Choices can narrow an issue's filed purpose while code faithfully implements that refinement. Reviewing both versions makes that divergence visible before merge.

#### Decisions

Keep correctness review unchanged and default older findings to defects. Unavailable edit history is explicit in the posted context summary. Cross-repository replay remains a coordinator post-merge check.

## 0.262.0 — 2026-12-09

### fix(coordinator): gate Done-when amendments on fresh authority

#### What changed

Refine, issue-write and decide refuse detected Done-when amendments without current scope-amendment authority. Verified live writes return founder notices, including every item affected by a shared Decision key, and lint warns on existing amendments without authority evidence. The coordinator playbook quotes the amended requirement and delivers those notices.

#### Why

Dated Decisions could defer or narrow filed acceptance without an authority check or founder notification.

#### Decisions

Share a deterministic body detector across lint and writers. Match quoted item text with the contract's bounded amendment vocabulary, and detect edited or removed requirements. Founder evidence passes only through decide's founder basis. Identified-Decision notice keys include a normalized content digest so changed amendments notify again while identical retries deduplicate. Optional result fields retain output format 1; the warning retains contract version 2.

### feat(refine): require Done-when design coverage and epic context

#### What changed

Refinement validates a numbered Done-when design map, routes narrowed rows through amendment authority, checks declared post-merge targets and refuses bounded contradictions with kept Choices. Briefs include epic, sibling and blocker intent plus optional repository production gates.

#### Why

Draft approval needs to account for every acceptance item, cross-leaf interactions and production scale. Coordinator guidance now reviews that coverage item by item and keeps production checks after merge.

#### Decisions

Reuse the scope-amendment item parser and authority gate. Keep the issue's bounded qualifier detector and optional production-gates file; semantic completeness remains coordinator judgement. The coordinator owns the real filed-leaf replay after merge.

### feat(filing): route groomed work to Epic filing

#### What changed

Add the explicit `file` route and packaged `foreman-file` skill. It files an Epic with native sub-issues, named dependencies, constrained agent leaves and a separate human verification leaf. Managed Epic creation uses a separate founder-request request variant with label and relation refusals; existing create callers still refuse Epics.

#### Why

Groomed multi-issue work on an existing repository needed a checked filing path that preserves production constraints, failure semantics, sibling interactions and verified premises.

#### Decisions

Follow #1482 D1 to allow one Epic with groomed leaves at the founder's request while keeping raw idea breakdown outside Foreman. Single-issue filing is unchanged. File requires a matching checkout and managed config.

## 0.261.12 — 2026-12-09

### fix(pair): accept after-change evidence covering red regressions

#### What changed

Pair merge planning and Foreman rearm recognize an `Evidence covers:` assertion linking a passing after-change check to a failed regression. Both readers validate matching passes, ordering and the evidence repeat policy, retaining unresolved failures and the original results and SHAs. Command text stays literal, including JavaScript arrows; ambiguous command pairs clear nothing.

#### Why

A repository can use its configured after-change check after reproducing a bug with a focused command, without repeating the focused run solely to clear its expected red failure.

#### Decisions

Coverage is a lane-written assertion checked structurally by code and for truth by Pair review. Red-commit and review requirements and refactor or risky-change repeat cadence stay in force. Contract version 2 stays because this PR-body marker adds no schema field or lint rule.

## 0.261.11 — 2026-12-09

### fix(github): record reported GraphQL query costs

#### What changed

Automated GraphQL query reads obtain GitHub's reported cost at the transport boundary and use it for budget spend. Pending budget records carry an optional reported cost while retaining their conservative cost for admission and older readers. Unsupported queries, response errors and missing or invalid costs keep the reserved bound.

#### Why

Conservative GraphQL reservations overstated actual usage in status and capacity reports. Measuring each response makes recorded spend reflect GitHub's charge without changing admission.

#### Decisions

Inject and strip an aliased rateLimit selection centrally so callers, cache keys and response shapes remain unchanged. Preserve ledger version 1 and reservation settlement. The coordinator compares live usage after release; this lane uses synthetic responses only.

### fix(pair): allow bounded service shutdown during recipe cleanup

#### What changed

Visual QA recipe cleanup receives its full fixed cleanup allowance, 60 seconds by default, independent of time consumed by replay. Timeout diagnostics report the recipe command's elapsed time and limit. Stuck commands still fail cleanup and release owned resources.

#### Why

The five-second cap could reject a healthy service shutdown after a successful replay. Command-specific timeout timing distinguishes that failure from recording reads and process teardown.

### fix(refine): identify unclosed fences hiding draft sections

#### What changed

Refine apply reports the opening line and trimmed fence text when an unclosed Markdown fence hides a draft section heading. The finding appears in human and JSON output, including dry runs, alongside existing missing-section findings.

#### Why

Missing-section findings alone pointed authors at a heading that was already present instead of the earlier fence that needed closing.

### fix(pair): publish large API commits through bounded tree requests

#### What changed

API publication builds each commit tree through consecutive requests of at most
100 entries, chaining each result as the next base tree. Complete trees are
verified before creating commits, preserving local commit boundaries and messages.

#### Why

GitHub can time out when one tree request contains hundreds of changed paths.
Smaller requests let a lane publish its tested history without splitting commits.

#### Decisions

Verify only each completed tree. Propagate tree-request failures without adding
retries, and update the branch only after all commits have been verified.

### fix(lanes): extend Claude background wait and diagnose expiry

#### What changed

Claude launches, resumes and notice deliveries receive a fixed 30-minute background wait, including isolated lanes. Resume recognizes the host's terminal expiry diagnostic when no valid result exists, reports timestamped evidence and supplies a correction to inspect and reuse partial work. Repeated expiries still require a reasoned override.

#### Why

The host's ten-minute default stopped background helpers before implementer lanes could finish and write their results.

#### Decisions

Use `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=1800000` for Claude only. Derive expiry from stderr without changing persisted state, retry budgets or host-failure accounting; valid results and higher-priority failures retain precedence.

## 0.261.10 — 2026-12-09

### refactor(cli): declare issue-write through define

#### What changed

Declare issue-write flags and generated help through the shared spec. Move request parsing and output handling into src/issue-write while preserving usage lines, refusal behavior, exit codes and JSON results.

#### Why

Remove duplicate flag declarations and keep command modules focused on wiring.

### refactor(authority): declare the command through the shared spec

#### What changed

Authority uses generated help and a typed subcommand decoder. Its handler lives in `src/authority/command.ts`, and readiness receives parsed input. The store, confirmation, refusal exit codes and JSON results keep their existing behavior.

#### Why

Remove the separate argument parser and duplicated flag help while keeping authority writes behind the existing checks.

#### Decisions

Keep handler validation and the shared CLI failure path. As agreed in the issue, unknown or incomplete readiness flags use the shared parser error, and help takes priority over readiness/role scope refusals. Declared flags outside a readiness or role mode use the documented per-subcommand refusal text.

The command wiring passes the first argv word into the handler so it preserves the refusal when flags precede `role` or `readiness`, using only the shared parser. Mode values derive from the accepted-flag table, and update extends the grant flag set.

### refactor(decide): declare the command through the shared spec

#### What changed

Declare decide flags and generated help through define, with the handler and authority modes in the decide domain module. Keep usage, refusal rules, exit codes, JSON reports and injected dependencies unchanged.

#### Why

Remove the duplicated parser and help declarations while keeping the GitHub write boundary intact.

### refactor(cli): declare pr-close through define

#### What changed

Declare `pr-close` through the shared command spec and move its handler into the lanes domain. Decode founder and delegated closure modes as a discriminated union.

#### Why

Remove duplicated parsing and help while preserving usage, refusals, authority checks, output and exit codes.

### refactor(cli): remove the retired command parsers

#### What changed

Delete the unused command-definition and shared argument parsers. Move the surviving error, help and snapshot helpers into modules with their own responsibilities, and update their consumers.

#### Why

Every command now uses define, so retaining the old parsers leaves an unused path for new commands. CLI help, refusals, exit codes, JSON output and lazy command imports stay unchanged.

#### Decisions

Keep error classification and help independent of snapshot loading. Narrow snapshot option types and remove the retired file's lint budget instead of carrying warnings into the new modules.

## 0.261.9 — 2026-12-09

### refactor(cli): move domain code out of command modules

#### What changed

Move command domain logic and shared helpers into their owning modules, and point domain callers and tests at those modules. Keep command entry points, dependency injection, output formats and lazy command loading intact. Enforce the command import boundary with a mechanical check.

#### Why

Domain modules should depend on their domain's interfaces rather than command wrappers. This makes the dependency direction explicit while preserving the CLI contract.

## 0.261.8 — 2026-12-08

### fix(cli): print command failures once and retain budget deferrals

#### What changed

Command errors preserve budget deferral metadata through error wrappers. Commands rethrow GitHub scheduling deferrals before printing a partial failure result, and measurement errors use the shared CLI failure formatter.

#### Why

Scripts must receive one JSON error document for a failure, including its retry eligibility, while existing stderr prefixes and structured non-deferral results remain stable.

## 0.261.7 — 2026-12-08

### refactor(cli): declare setup, reporting and tracker commands

#### What changed

Declare the remaining 19 setup, reporting and tracker commands through `define`, generating their help from typed flag specs. Add repeatable strings, optional duplicate refusal and prefixed usage diagnostics to the shared parser.

#### Why

Remove copied parsers and help tables while preserving usage lines, JSON results, exit statuses and dependency injection.

#### Decisions

Keep ci-profile's existing prefixed parse errors and command-specific error wrappers. As decided on the issue, activity, capacity-clear, install-distribution and upgrade reject a bare `--` terminator with usage. Keep repeatable flags as arrays and preserve absence where domain operations distinguish it from false.

## 0.261.6 — 2026-12-08

### refactor(cli): declare visual, check and diagnostic commands

#### What changed

Declare the twelve Visual QA, check, diagnostic, measurement and design commands through the shared typed command spec. Generate their option help from the same declarations used to parse arguments.

#### Why

Remove duplicated flag tables and help blocks while preserving usage lines, validation, output and lazy loading.

#### Decisions

Add raw positional binding and trailing argv on repository checkouts. Keep command-specific validation and failure handling, named ledger writers and injected output.

### test(ledger): audit writes inside anonymous handlers

#### What changed

The ledger writer audit scans call sites throughout `src`, attributing writes to their enclosing named function, `define` command or module. Synthetic source cases cover anonymous handlers, nested arrows, fallback calls and non-writing references.

#### Why

Scanning only named function declarations let anonymous handlers escape the writer coverage gate.

## 0.261.5 — 2026-12-08

### refactor(cli): declare the lane and supervision commands through the define spec

#### What changed

`launch`, `resume`, `stop`, `notify`, `watch`, `watch-service`, `lanes`, `reconcile`, `retire`, `disarm`, `status`, `hold`, `verify`, `pr-ready`, `recovery-prompt` and `credential-broker` are declared through `define`. Their help is generated from the spec. `define` gains the `repo-number`, `flags-only` and `action-repo` modes, a raw `--checkout`, unvalidated repository text, a `usageError` union with a `throw` kind, a declared `badFlag` behaviour and an injected signal. The spec types moved to `src/define-spec.ts`.

#### Why

These commands parsed flags and printed help by hand, so each flag was declared twice and help blocks were copied per command.

#### Decisions

Usage lines, exit codes, JSON output and budget attribution are unchanged. Generated help lines may differ in alignment, and the `--checkout` line now follows the command's own flags. When one call has a bad positional and also a bad `--start-timeout`, a bad `--route` combination or a bad integer flag value, the command now prints its usage line first. Help goes through an injected `deps.out` writer when the deps carry one, so `define` keeps three parameters.

### chore(lanes): run only changed and invariant tests before a lane pushes

#### What changed

`pnpm test:changed [<base>] [<files>]` runs the test files a branch adds or edits against its merge-base with `<base>` (default `origin/main`), the Foreman test named after each changed `src` module, any listed files and an always-run set of repository-wide invariant tests (`ledger-lock-discipline`, `output-formats`, `cli`), across the Foreman, Pair and Workflow suites with their own runners and serial lists. AGENTS.md "Changes and checks" makes it the only pre-push test step: `pnpm test:changed <last pushed head>` after a review fix, only the static checks and conflict-edited tests after a rebase, and no full suite or `pnpm check`. A failure in a test the branch did not add, edit or name is reported in the PR body, not investigated. `pnpm test:hosts` stays required for distribution and host adapter changes, because CI does not run it. The lane note no longer asks for checks to be rerun on a rebased head.

#### Why

Lanes ran the full `pnpm check` (10 to 15 minutes) whenever a change touched an exported signature used elsewhere or a rebase brought in changes to the same files, so most epic #1383 refactors ran it at least once and some twice. The pilot repository already runs only changed tests. Foreman keeps an always-run invariant set because a red `check` on `main` stops admission, and the 2026-12-08 incident (#1454) came from a repository-wide test the lane never edited.

#### Decisions

The full-suite triggers for shared test support, the hermetic import, the serial list and the test runner (#1250) are removed too: the `check` on `main` runs every suite after each merge. `pair.evidence_repeat: once-per-pr` is left for after the lane, reviewer and coordinator hosts run Pair from v0.261.0 or later, because an older Pair refuses the key.

## 0.261.4 — 2026-12-08

### refactor(cli): declare ten commands through one typed define spec with generated help

#### What changed

`src/define.ts` adds `define(spec, defaults, handler)`. One spec declares a command's usage lines, its positional mode (`none`, `repo`, `repo-or-snapshot` or `repo-checkout`), its flags and its JSON switch. From that spec `define` builds the strict `parseArgs` parser, the help text and the usage errors. The handler returns a report, a streamed result, a usage error or an invalid-argument message. `config`, `finding`, `handover`, `rearm`, `lint`, `migrate`, `plan`, `project-sync`, `state` and `credential-relay` now use it. `src/cli.ts` attributes the GitHub budget to the repository positional their specs declare, so value flags the old help-text match missed (goal selectors such as `--milestone v1/beta`) are no longer mistaken for the repository. `defineCommand` and its tests are removed.

#### Why

Three argument parsers declared every flag twice, and the help blocks drifted from the parsers they described.

#### Decisions

Help lines are generated at one column, so the whitespace in `finding` and `project-sync` help changes. Usage lines are unchanged. `migrate` no longer parses `--save-snapshot`, which it always refused: it now fails as an unknown option, still with exit 2. A `none` command refuses every argument other than `--help` with its usage line, which keeps `credential-relay`'s refusals unchanged.

## 0.261.3 — 2026-12-08

### refactor(lanes): model lane state as one union and share one session path

#### What changed

Lane code reads a ledger row as one state: reserved, running, stopped or ended. The stored row is unchanged. Launch, resume and notify start a harness through one session step with three spawn-failure endings, and watch, start checks and resume evidence classify exits with one function and one order. The ledger, notices, route exhaustion marks and launcher files share one lock and atomic write. `verify`'s merged-PR pass now treats a lane with an unresolved attempt reservation as possibly live and leaves it unchanged with `#N unresolved attempt reservation <id>`.

#### Why

Each command repeated its own status checks, start sequence, exit classifier and file locking, and verify's merged-PR pass could release a lane whose reserved start might still be running.

#### Decisions

- Resume's tail evidence now follows the shared order, so a model-host message in the tails is no longer also read as a transport failure.
- A launch refused under the ledger lock no longer moves the earlier attempt's files aside; files move only when the harness is about to start.

## 0.261.2 — 2026-12-08

### refactor(visual): run Visual QA pipelines through one pinning step, transport and runner

#### What changed

The three Visual QA runners (`run-visual-qa`, `run-visual-default`, `visual-recapture`) share one pinning step, one founder-side and one lane-side helper transport, and one runner harness for signals, slot leases and cleanup. `run-visual-qa` returns typed outcomes over a `Screen` union. The contract schema defines the `visual_qa` and `visual_default` ledger rows, and one function claims them. Watch schedules held rows by a hold kind derived from the reason. Published checks, statuses, JSON output and error strings are unchanged, and ledgers written by earlier releases still load.

#### Why

The runners repeated the same pinning, transport, signal and claim code with small differences, and the ledger validators restated the row shapes by hand. One path each makes the Visual QA pipeline easier to change.

#### Decisions

- The hold kind is derived from the reason text and never persisted, so rows already on disk keep their meaning.
- The ledger row definitions live in `command-results.schema.json` behind `validateLedgerRow`; cross-row rules (unique heads, commits and run ids) stay in code.
- Every gate answer is validated before the run keeps it, so a malformed dry-run answer fails the run with `Malformed QA gate answer` without leaking into the recorded result, as the publishing call already did.

## 0.261.1 — 2026-12-08

### refactor(planner): type in-process statuses and read the parsed refine draft

#### What changed

Check results, lane thread starts and plan ready items carry a symbol-keyed status, so publication, the resume and notify exit codes, launch refusals and goal progress no longer match reason text. Refine's structure and apply stages read fields that `parseDraft` computes once. Plan tests share one config and issue factory, and the load-hold tests are one table.

#### Why

Matching human-readable reasons couples behaviour to display text, and refine re-read raw markdown after it had already parsed the draft.

#### Decisions

The statuses use symbol keys, which `JSON.stringify` skips, so JSON output and persisted formats are unchanged. The plan ready-item status is optional because journal and handover rows share the ready-item type and never carry it.

## 0.261.0 — 2026-12-08

### refactor(lanes): share one transport and policy table across the lane security boundary

#### What changed

The lane and diagnostic boundaries build their sudo argument vectors in one module, `src/lanes/account-transport.ts`, with the same argv as before. The credential broker answers each request kind from one policy table and one mint path. Authority checks and readiness resolve grant goals through one resolver, and `authority` grants and roles confirm and commit through one helper. Diagnostic and founder-approval requests are unions on their mode, and the string-matched errors are error classes. The four protected-ancestor walks share one walk. `src/lanes/broker.ts` is now `src/lanes/supervisor.ts` and `src/lanes/relay.ts` is now `src/lanes/output-relay.ts`; liveness still recognises lanes started under the old supervisor name.

#### Why

Each piece of the boundary was written several times, which made the boundary harder to review than the protection it gives. What each account can run or read does not change.

#### Decisions

`boundaryArgv` and `displayBoundaryArgv` keep their signatures in `src/lanes/identity.ts` and are built on the shared transport, so their callers do not change. The protected-ancestor walk stats synchronously so that the credential relay's synchronous registration can use it. The renamed files keep their lint budgets under their new names.

### refactor(measure): model the ticket as a union and validate stored rows with AJV

#### What changed

A measure ticket is now a union with one variant per state (`issued`, `expired`, `claimed`, `imported`), and the code that reads it narrows on `state` instead of testing optional fields. Claims and imports build a new ticket and replace the stored row instead of mutating it. The measure store validates `tickets.json`, `parameter-sets.json`, `results.json` and `verifications.json` with a JSON Schema compiled by AJV (`src/measure/store-schema.ts`), plus one function for the cross-field rules a schema cannot express. The hand-written structural validators are gone.

#### Why

The validators restated the valid field combinations of a record of optional fields. One schema and one union make the measure state easier to change safely. Every stored file that loaded before still loads, every row refused before is still refused, and command output, file formats, versions and exit codes are unchanged.

#### Decisions

- Dates stay as lenient as before: the schema checks them with a `timestamp` format that accepts any string `Date.parse` accepts, which `store.ts` registers on its own AJV instance. This keeps the check for result and verification dates in the schema as well.
- "Production needs authority" is an `anyOf` instead of `if`/`then`, because the linter refuses a `then` key on an object.

### refactor(issue-write): model IssueWriteRequest as one variant per mode

#### What changed

`IssueWriteRequest` is now a union discriminated by `mode` (`append`, `migrate-question`, `close`, `reclassify`, `edit`, `create`, `create-unmanaged`). Closures carry a nested `closeMode` union, and appends carry a nested decision or question `entry`. `foreman issue-write` selects the mode from the flags present and parses only that mode's grammar, which replaces the single combined usage condition. The usage text, exit codes and `--json` results are unchanged.

#### Why

The request had 35 optional fields checked by one 177-line condition, so every new mode or flag was threaded through one fragile shape.

#### Decisions

- Founder-owned questions, ruled closures and reclassifications require an authority basis in the type. Evidence-only closures and other question owners cannot carry one.
- A whole-body edit is `replaceBody`, and only that edit can carry `expectRevision` and an incident pair. A create carries either `blockedBy` or a `prerequisite`, never both.
- The append idempotency marker keeps its identity fields, so markers already recorded in issue bodies still match.

### feat(pair): honor a repository policy for repeating refactor and risky-change evidence

#### What changed

A repository can set `pair.evidence_repeat` in `.github/foreman.yml` to `every-head` (the default, today's cadence) or `once-per-pr`. Under `once-per-pr`, a lane runs the refactor characterization on the base and its first implementation head, and the risky-change command at its first PR head. Later review-fix, CI-fix and rebase pushes repeat a command only when a review finding asks for it or the command's latest result failed. Pair validates the setting, `foreman refine` passes it to the drafter, and the implement skill records each skipped repeat as `not repeated: once-per-pr`. Under `once-per-pr`, Pair `merge-plan` and Foreman `rearm` count each command's latest `Evidence result:` on any head, so an earlier failure blocks arming until a later pass. Under `every-head` both keep the current-head rule exactly.

#### Why

Repeating a slow characterization or scale check after a one-line review fix cost a pilot lane about 27 minutes. Repositories that accept once-per-PR evidence needed a declared policy that refinement, the implementer and the merge gates all read the same way.

#### Decisions

While `PAIR_LAUNCHER_FILE` is set, Pair takes `evidence_repeat` only from the launcher, which Foreman builds from the default branch. A branch's `.pair.json`, a user file or a flag therefore cannot relax a lane's evidence. The contract stays at version 2, because Pair already refused the unknown key everywhere a lane could run.

### feat(planner): defer redrafts whose lane conflicts with a running lane

#### What changed

`plan.refinement.candidates` leaves out a refinable row whose existing valid lane conflicts with a running lane, its open PR files or an unlinked open PR footprint. The row stays in the `refinable` queue, in its waiting group. Each plan recomputes the conflict, so the row is offered again once the running lane releases its footprint.

#### Why

A stale spec redrafted while a conflicting lane runs goes stale again when that lane merges, so the draft is wasted and apply rejects it.

#### Decisions

- The filter reuses the planner's existing running-lane conflict check, the same one that orders the `refinable` queue, and stores no deferral.
- Rows without a valid lane, `refine_ahead_candidates`, `refinement.count` and explicit single-issue refinement are unchanged.

## 0.260.6 — 2026-12-08

### refactor(doctor): share one installation facts layer across doctor, upgrade and init

#### What changed

Doctor, upgrade, install-distribution and the install hook now read lane accounts, registered distributions, Pair digests, skill links and the lane environment from one facts module. Doctor reads everything first, then judges a table of check rows, each with its own readiness flag. Upgrade runs one list of steps for dry and live runs, and calls install-distribution in process. Init parses the configuration once.

#### Why

Each command had its own copy of the same probes. The copies drifted in small ways, and every change to an installation probe had to be made several times.

#### Decisions

- Digest comparison has two modes: lane Pair checks compare the release-listed subset; the reviewer copy must match exactly.
- The lane environment has one constructor. Each caller keeps its current PATH and login variables.
- A failed install-distribution run inside upgrade becomes a failed `pair-hosts` step instead of an unreadable report.
- An upgrade dry run reports discovery and watch-service read errors as failed steps instead of aborting.

### refactor(distribution): embed workflow stages at generation and share the Pair asset list

#### What changed

Distribution generation now embeds `shape-product`, `plan-release` and `publish-backlog` into `skills/develop-product/stages/` (renaming `SKILL.md` to `STAGE.md`) and rejects develop-product modules that import outside the folder. The committed stage copies and `packages/workflow/scripts/embed-stages.mjs` are gone. The generator's copy list, its required-asset check and the release script's source paths read one `scripts/distribution/pair-assets.json`. The twelve invalid example manifests are now patch rows in the preview tests. The release layout and receipt are unchanged.

#### Why

The stage copies duplicated about 4,400 lines that a script kept in step, and the Pair asset list existed in four places.

#### Decisions

- `pair-assets.json` lists `entrypoints` (the `bin/` entrypoints) separately from `files`. The required-asset check uses both, so no file is listed twice.
- `check-skills.mjs --skip-skill develop-product` keeps the checkout pass over the other skills. The develop-product tests check a temporary embedded copy.
- The installer keeps its own list, and a distribution test requires every asset it names to be in the shared list.

### fix(budget): re-anchor GitHub admission to newer rate-limit observations

#### What changed

Shared GitHub admission now re-anchors to GitHub's own count. Each `admission.json` row records `observed_remaining`, the count it last anchored to. A response for the same credential, bucket and reset whose remaining is strictly lower sets admission's remaining to that count minus in-flight reservations; equal or higher counts, including stale responses that complete late, still cannot raise it. Rows written before this change adopt the next observation's count and behave as before until a lower one arrives.

A `gh` attempt that fails to connect or times out before producing any response output now releases its reservation instead of holding the full charge until reset.

#### Why

Coordinators sharing one App installation were deferred with `graphql budget deferred` while GitHub reported most of the GraphQL bucket remaining. Admission charged every GraphQL request its conservative bound and only ever lowered remaining within a reset window, so a newer and higher observation never restored capacity.

#### Decisions

- Re-anchor on strictly lower observed counts rather than settling each request from `x-ratelimit-used` deltas, which concurrent requests make ambiguous. GitHub's count only falls within a reset window, so value ordering rejects stale responses regardless of completion order or clocks.
- Requests GitHub has already counted but admission still holds as pending are subtracted twice until they settle, which errs on the conservative side.
- A non-integer or negative `observed_remaining` makes admission state malformed and fails safely.

### refactor(reconcile): read merge evidence only for lanes that can still owe an action

#### What changed

`foreman reconcile` no longer reads lane merge evidence for `merged` lanes whose work is finished and verified. It still reads it for every other inactive lane, and for a `merged` lane whose issue is open, that has a ledger question row, or whose issue a merged PR behind one of the newest five main commits closes or names by branch. The merge read now follows the watch poll. The open pull request read behind disarm decisions requests at most 20 closing issues and 20 labels per issue.

#### Why

Reconcile read closing pull requests and check rollups for every historical lane on each run, so its GitHub cost and run time grew with lane history. The output for the same repository state is unchanged.

#### Decisions

- A `merged` lane is the ledger's record of a verified lane: verify ends it as `merged`, and `currentLaneMerge` already ignores it.
- The disarm read keeps its fail-closed truncation error at the lower limits; a pull request closing more than 20 issues, or an issue with more than 20 labels, fails the read.

### fix(doctor): pass the gh auth status probe as literal arguments

#### What changed

Doctor's local credential probe passes `gh auth status --active --hostname github.com --json hosts` as an array of literal arguments again, so the GitHub boundary test recognises it as the allowed `auth status` probe. The command and its output handling are unchanged.

#### Why

#1422 built the arguments with `.split(" ")`, which the boundary test reads as one argument and reports as a `gh` call outside the transport, turning `main` red at 57dd1ea.

## 0.260.5 — 2026-12-08

### refactor(body): read and splice issue sections through shared modules

#### What changed

`src/foreman-block.ts` is the only reader of an issue's `## Foreman` block. It returns the block as absent, invalid (keeping its `design.for` number) or valid, and the planner, state, lint, run-check, measure, refine and design modules read through it. `src/body-splice.ts` holds the byte-preserving line offsets, section ranges, decision insertion and the nothing-else-changed guard. Refine, issue-write, decide, design and hold use it in place of their private splices. `src/issue-edit.ts` writes a body, reads it back and returns `verified`, `concurrent-edit` or `mismatch`; hold, decide and issue-write map that outcome to their existing refusal reasons. The refine draft and structure modules use the shared fence tracker from `src/body.ts`. Behaviour, flags and JSON output are unchanged.

#### Why

The `## Foreman` block was parsed in nine places, and five places spliced sections by byte offset.

#### Decisions

- A body with more than one yaml fence keeps its current reading (the first fence) in the shared reader. Making it invalid there would change planner results and lint findings, which this refactor keeps unchanged. Refine's draft check still requires exactly one fence.
- The nothing-else-changed guard runs when the edit is planned, so dry runs refuse with the same reasons as before.

## 0.260.4 — 2026-12-08

### refactor(pair): split the runner into typed modules

#### What changed

`packages/pair/bin/pair.mjs` is now a command table over typed sibling modules for configuration, GitHub access, jobs, arguments, the reviewer harness, performance evidence, reviews, merging and serve. `pnpm typecheck` checks them through `packages/pair/tsconfig.json`. Commands, flags, output, exit codes and the persisted job, result, loop and ledger files are unchanged.

- The run mode is an explicit value passed from the entry instead of a process-wide flag.
- One function, `endJob`, ends a job and records its pending check outcome.
- `gh` access goes through one runner and one page reader in `github.mjs`.
- Subcommand flags are `util.parseArgs` tables in `args.mjs`.
- Per-key configuration checks are read from `config.schema.json`, and `scripts/config-schema.mjs` writes its model lists from the catalogue.
- `merge-plan` decides in a pure `planMerge(facts)`.
- The Codex host README is generated from the Claude Code one when a distribution is built, and is no longer committed.

#### Why

The 8,185-line runner carried 197 lint warnings, was not type-checked and repeated its GitHub calls, paging, argument parsing and job endings in several places.

#### Decisions

- `gh` reads that return JSON now share a 30 second timeout and a 16 MiB output limit, including reads that had no timeout. Writes sent through `gh` keep none.
- A value that fails a `gh` page check is reported as `gh returned invalid <what>`.
- An installed Pair copy needs the whole `bin` directory: a copy holding only `pair.mjs` fails at import.
- Malformed state that used to end in a `TypeError` now ends in a named error; the exit status is the same.

## 0.260.3 — 2026-12-08

### refactor(status): derive status, reconcile and handover from one observation

#### What changed

`status`, `reconcile` and `handover` gather one `Observation` (`src/observation/observe.ts`) and render one pure `derive` result (`src/observation/derive.ts`): plan, PR attention, main health and alerts. `deriveStatus` and `deriveHandover` no longer plan, parse the config or compute attention themselves, and reconcile plans once instead of twice.

PR attention reasons, their order and the gate labels are defined once in `src/watch/pr-attention.ts`. Lane facts are one `LaneView` record per lane instead of six parallel maps. Watch takes its refinement count and issue states from one planning call and samples stalled and overdue lanes through the helper the commands use.

Command JSON, watch events, attention fingerprints and the saved `watch.json` are unchanged.

#### Why

The three commands and watch each gathered the same inputs and recomputed attention, health and alerts with their own copies of the reason order and gate labels, so a rule change had to be made in several places.

#### Decisions

- `watch.json` keeps its six lane fields, written by one projection (`savedWatchState`); a restored baseline carries no lane views, because nothing reads lane facts from the previous state.
- Watch shares the vocabulary, `LaneView`, the lane sampling and the planning call, but does not call `derive`: it feeds attention its own clock, the lanes after this poll's exits and the occupied-issue set, and `derive` over the snapshot would change its events.
- `Observation.release` is null when the release source was not read; status then detects it from the configuration as before.
- Operator-only alerts (seeds, distribution and reviewer-copy drift, Visual QA watch) are appended after the derived alerts, which is their existing position.
- The repeated watch test setup moved to `test/support/watch-harness.ts`, and PR attention cases became one table in `test/pr-attention.test.ts` whose fingerprints were produced by `main`.

## 0.260.2 — 2026-12-08

### refactor(github): collapse the GitHub layer into typed generic calls

#### What changed

`src/github.ts` now has one implementation each for aliased batch queries, GraphQL and REST pagination, same-repository filtering, missing-alias errors and Foreman App requests. Every `gh api` write is built by one REST or one GraphQL argument builder with the same argv as before, and GraphQL mutations are confirmed by one helper.

Read reuse is an argument: `fetchSnapshot`, `fetchBaseComparison`, `fetchFileText`, `fileBytes` and `fetchWorkflowFiles` take `{ reuse: "coordinator" }`, and `status`, `state`, `lint`, `plan`, `lanes`, `reconcile`, `handover` and `refine` pass it. Every other read is fresh, so the fresh-read wrappers, the CLI's command list and the ambient `readReuse` context field are gone. The read identity is `{ kind: "operator" } | { kind: "app", repo }`.

Resume, verify and watch decide which PRs belong to a lane through one rule. A dead lane's branch-named PR in `watch` now has to pass the named-PR check, as it already did in `resume` and `verify`: a PR on the issue's branch that closes a different issue no longer counts.

`fetchSnapshot` shares the base comparison with `fetchBaseComparison`. `implementerRole` and `designerRole` share one resolver, and the designer accepts exactly the models Pair's configuration schema lists for `designer_model`.

#### Why

The layer repeated the same paging, batching, filtering and confirmation code in each function, and commands had to wrap themselves to opt out of a read policy that readers consulted through ambient context.

#### Decisions

- The lane-PR rule is one function over the PRs each reader already fetched, plus one shared read of the recent branch window. A per-lane fetch would add requests to every watch poll, which keeps its lanes in the poll query.
- All three readers now fall back to the branch window when the issue has no closing PR in the repository, and list the result-named PR last.
- The removed wrappers also made a budget deferral fail the wrapped function even when its code had recovered from the deferred read, so a deferred command prints one error and no partial result. The ten wrappers around a whole command are removed, because the CLI applies the same rule when the command returns. The eighteen around a library function or a write remain as `deferralBoundary`.
- `.github/foreman.yml` raw-text reads share the file reader. The snapshot, the automated-policy bootstrap and resume keep their transports, which carry the immutable store, ETag revalidation and a combined query.
- `specLabelArgs` stays a `gh issue edit` command: it adds and removes a label in one call, which the REST builder cannot express with the same argv.
- A `gpt-` designer model outside Pair's list reports `designer_model <value> is not a supported Codex model ID (…)`.

## 0.260.1 — 2026-12-08

### refactor(pair): share one core across the Visual QA executables

#### What changed

Pair's Visual QA executables now take their schema checker, canonical JSON, review ids, GitHub call, verdict folding, section fitting and attestation reading from one module, `packages/pair/bin/qa-core.mjs`. The QA schemas name each repeated shape once under `$defs`. The assessment, publication and gate decisions are pure functions with table tests.

Published reviews and checks, gate output, stored rounds, verdicts and the error strings Foreman matches are unchanged.

#### Why

Five executables each carried their own checker, each supporting a different part of JSON Schema, alongside copies of the same hashing, GitHub and fitting code. A schema keyword could be enforced by one executable and ignored by the next.

#### Decisions

- The shared checker gives Ajv's answer for every keyword the QA schemas use; a table compares the two over every QA schema. `qa-assess` alone keeps rejecting whitespace-only strings where a minimum length applies.
- Inputs a retired checker judged differently are recorded with its answer and Ajv's. None is a document the live pipeline produces: numbers beyond the safe integer range, attestation strings and decision selections over their declared bounds, and repeated `degraded_waits` entries.
- Gate and publication now read the attestation the way status does, so they also accept CRLF line endings, and the gate validates paginated list responses as strictly as publication.

## 0.260.0 — 2026-12-08

### refactor(eval)!: delete the simulated scenario harness

#### What changed

`pnpm scenarios`, its scripted agent, the 59 simulated-only scenarios with their graders, the coverage lists, the regression transforms and the CI scenario shard are gone. `foreman eval` keeps its 30 cases, blinded live comparison, judge, spend cap and version-1 `eval-report.json`; the code it runs now lives under `scripts/eval`. The runner's own `report.json` no longer carries coverage fields (`coverage`, per-scenario `covers`, `metrics.*.covered`) or `workflow.*.transforms`.

CI runs `pnpm typecheck` on the first shared shard, and the two shards are named `shared 1/2` and `shared 2/2`.

The coordinator enforcer inventory no longer accepts `scenario:` entries. Rules that named a scenario now cite an existing command refusal or are marked `unenforced`.

#### Why

Simulated scenarios had a scripted agent choose its actions by matching skill text, so they checked prose, which AGENTS.md says is not an enforcer. They cost about 9,000 lines and a CI shard that every skill edit had to satisfy.

#### Decisions

- `unenforced` is a new inventory marker for a mechanical rule with no CLI field, refusal, lint rule or open implementation issue. Three rules carry it; no new enforcer was added.
- Tests of the code `foreman eval` still runs (tracker shim refusals, host turn capture, login-shell paths, the three graders) moved to `test/eval-sandbox.test.ts`.
- Lint budgets moved with the five files that moved to `scripts/eval`, then dropped to their new counts.

## 0.259.0 — 2026-12-07

### refactor(state)!: remove readers for retired local state and manifest formats

#### What changed

Foreman reads only the local state and manifest formats it writes today.

- **Ledgers are version 2.** A version-1 ledger that holds records is refused: every ledger-backed command exits 2 with an error that names the file and says to move it aside, or to set `"version": 2` and add `"reservations": []` to keep its records. A version-1 ledger holding only `version`, `repo` and an empty `lanes` array, such as the `qa-slots` and `pr-check-slots` lock ledgers older releases created, still loads as an empty version-2 ledger.
- **Watch baselines** written before 2026-10-20 are quarantined and rebuilt. Current baselines load unchanged and repeat no alert.
- **Upgrade** requires the `FOREMAN_UPGRADE_*` variables that parents from 0.233 pass, and skill installation no longer repoints links from before 0.122.
- **The backlog publisher** accepts only manifest version 2 and checks Foreman with one `foreman --version --json` probe.

#### Why

Only three dormant repositories still held such state, yet every change to these loaders had to keep the old paths working.

#### Decisions

- A retired format is refused or quarantined, never silently misread.
- Lock-only version-1 ledgers stay readable, because refusing them would stop Visual QA and PR-check slot claims after an upgrade.
- Before installing this release, move aside any version-1 `ledger.json` that holds lanes under `~/.local/state/foreman/<owner>/<repo>/`.

## 0.258.0 — 2026-12-07

### refactor(pair)!: delete unused Visual QA pilot tools and legacy receipts

#### What changed

Pair no longer ships `qa-repair`, controlled inspection sessions (`qa-replay session` and the assessment's `--source`, `--recipe` and `--playwright` options) or v1 and v2 QA receipts. `validate` refuses an old receipt, and publication, the gate and `status-qa` treat it as missing. Assessments without a session behave exactly as before.

#### Why

The live Visual QA pipeline never reaches these tools, and Pair has written only v3 receipts since 2026-11-08.

## 0.257.0 — 2026-12-07

### refactor(pair)!: delete triage and the shadow sweep

#### What changed

Pair no longer has triage or the shadow sweep. Foreman no longer has `foreman sweep` and no longer schedules sweeps. The status `sweep` field is always `null`, and `lanes --json` no longer includes sweep records. Pair configs that contain `triage`, `split_threshold`, `sweep_model` or `sweep_effort`, and `.github/foreman.yml` files that declare `sweep`, still load, and those keys are ignored.

#### Why

Triage was off in every configuration and called an external API when it was on. The shadow sweep was never configured and filed nothing. Together they carried about 7,000 lines.

## 0.256.1 — 2026-12-07

### chore(lint): enforce AI code rules with a per-file warning budget

#### What changed

`pnpm lint:code` now runs type-aware Oxlint (`oxlint-tsgolint`) in one pass with rules aimed at common faults in AI-written code: `any` and unsafe `any` flows, unchecked and non-null assertions, conditions the types already decide, non-exhaustive switches, and limits on complexity, nesting, parameters, function and file length. `scripts/lint-budget.json` records each file's current warning count. Lint fails when a file gains a warning, printing only that file's warnings, and when a file drops below its count until `pnpm lint:budget` records the lower count. `pnpm lint:budget` only lowers counts. The separate assertion lint pass joined the main configuration.

#### Why

Lanes write most of the code and repeat the patterns the 2026-12-07 simplification review found. A lint failure stops a pattern on the line that adds it, and the per-file budget lets the rules apply now while existing debt can only shrink.

#### Decisions

- Per-file counts instead of one global number, so a failure names the file and a new warning cannot be traded for a fix elsewhere.
- Type-aware rules apply to TypeScript only; untyped Pair and workflow JavaScript gets the other rules.
- CI is unchanged: lanes already run `pnpm lint:code` before every push.

### fix(lanes): keep retire and verify off lanes with an unresolved start

#### What changed

`retire` refuses a stopped lane whose attempt reservation is still unresolved, and verify's abandon pass leaves such a lane unchanged with a notice naming the reservation.

#### Why

An uncertain start saves the lane as stopped while its process may still be running, so either command could abandon a working lane.

### fix(lanes): resolve the outcome of a lane that exits before startup

#### What changed

When a lane's process exits before its startup marker, launch, resume and notify now record the outcome watch would give it, using the PRs they read before spawning. Reconcile then raises its ruling for the lane.

#### Why

The lane kept outcome `running` after it had ended, and watch only resolves running lanes, so the failure went unnoticed.

### fix(pair): refuse role models the config schema excludes

#### What changed

`pair config` refuses a model that the config schema excludes for that role, such as `claude-fable-5-2` for the designer, and lists the allowed models. The allowed models come from the schema's per-role lists.

#### Why

Pair saved such a model and then rejected it when a design lane read the configuration.

## 0.256.0 — 2026-12-05

### feat(visual): preview reference recaptures from pinned default revisions

#### What changed

Added optional `visual-recapture` previews with full private before/after captures, deterministic PNG differences and a highlighted comparison. Verified missing states report `unreachable`; tool and evidence failures remain blocked or held. References and QA ledger records are never replaced or written.

#### Why

The coordinator can inspect stale-reference proposals and incidental drift before an acceptance-only update, or link a scoped Decision and post-merge recapture when the default branch cannot render the state.

#### Decisions

Every changed region is shown beside the declared acceptance details; attribution and disposition remain coordinator judgement under existing authority. PNG comparison uses Node built-ins and bounds decoded image allocations.

## 0.255.1 — 2026-12-05

### fix(pair): keep unknown QA evidence citations as non-blocking notes

#### What changed

Reviewer discrepancies reaching the unknown or non-image evidence check become non-blocking observations without limitations. Complete declared-detail coverage can pass and publish with the observation listed as a warning note.

#### Why

An extra unverifiable citation left otherwise covered screens undecided. Earlier verification failures, invalid actual regions, validated discrepancies and coverage requirements retain their existing behavior. Legacy stored failed-check values remain valid and blocking.

## 0.255.0 — 2026-12-05

### feat(visual): verify UI collections against trusted synthetic records

#### What changed

Approved scenarios can bind repeated elements to a record in the default-branch seed export and a named replay `texts` measurement. Pair compares ordered lists or multisets in code, reports membership mismatches, and keeps missing or ambiguous evidence undecided. Presentation remains independently reviewed.

#### Why

Legitimate changes to repeated synthetic values should pass without hiding missing, extra, duplicated or misattributed members.

#### Decisions

Expected members and the export digest participate in review identity and are resolved from trusted bytes rather than authored scenario content. Measurement string arrays extend the assessment output schema because the existing font-object array variant cannot represent them. Default-branch certification uses the same resolver to preserve this trust boundary.

## 0.254.1 — 2026-12-05

### fix(visual): preserve explicit acceptance Decisions within prompt budgets

#### What changed

Select trusted explicit Decisions before Choices, report omitted Choices and unavailable provenance, and hold oversized Decision sets before assessment or reuse. Refresh unchanged-head eligibility when linked acceptance changes. Pair reviews display bounded selection advice.

#### Why

Oversized issue Choices silently dropped all trusted acceptance, allowing reviewers to enforce superseded details.

#### Decisions

Retain budgets, provenance and supersession rules, review identity, authority and attempt limits. Keep ordinary attestations compatible with the earlier closed Pair schema. Update the trusted QA Pair copy after the Pair release before using selection advice.

## 0.254.0 — 2026-12-04

### feat(lanes): accept GPT 6.2 and Fable 5.2 role models

#### What changed

Reviewer and implementer roles accept `gpt-6.2-sol`, `gpt-6.2-astra` and `claude-fable-5-2`, including protected machine configuration. Pair lists their displays and supported efforts; Foreman routes the explicit Fable model to Claude Code.

#### Why

The existing catalogues and validators rejected these selections before they could reach the requested harness.

#### Decisions

Reviewer attribution preserves the Fable-5.2 display for exact and dated host IDs. Shared configuration retains the existing sweep-model restrictions in both readers.

Keep the `fable` alias, all defaults, and designer and sweep schema enums unchanged. Fable 5.2 uses the host's exact `claude-fable-5-2` identifier and Claude efforts through `max`; GPT 6.2 supports efforts through `ultra`.

## 0.253.0 — 2026-12-03

### feat(lanes): require current performance decisions before rearming

#### What changed

Rearm and reconcile share performance classification and the read-only measurement resolver. Arming requires the latest trusted decision to match current inputs, including parameter versions and staging authority. Previously measured PRs need an explicit no-obligation decision when their last performance issue is removed.

An explicit `--performance-measured --pr` route admits eligible performance hand-backs without resuming the lane or spending an attempt. CLEAN PRs remain founder-only.

#### Why

A green check can outlive a changed specification, declaration, measurement or revoked grant. Re-resolving at arming prevents stale decisions from authorizing auto-merge.

#### Decisions

Compare canonical decisions except for their timestamps; reuse the existing resolver rather than duplicating measurement policy. Run all existing eligibility guards before collecting performance evidence, preserving skips and refusals without extra reads. Leave already armed PRs outside this check.

## 0.252.0 — 2026-12-03

### feat(pair): gate performance arming on trusted Foreman decisions

#### What changed

Pair merge planning checks current Foreman performance decisions before arming, including closing-issue plans, block digests, workload declaration identity and the 15 minute validity window. Foreman supplies the trusted App id only through workload-enabled launchers; doctor detects an outdated installed Pair.

#### Why

Performance PRs previously armed without measurements. Removed closing links and stale successful checks must not silently bypass obligations.

#### Decisions

Keep ordinary PRs unchanged. Already armed PRs are not rechecked. The performance check is not ruleset-required. Pair trusts private grant and parameter inputs only within the decision window.

Foreign closing issues still participate in approval, red evidence and visual gates; only performance classification filters by repository. Decision completion matches GitHub's second precision, while freshness retains milliseconds.

## 0.251.0 — 2026-12-03

### feat(measure): track post-merge performance verification

#### What changed

File idempotent verification Tasks for merged performance obligations, preserve parentage and gate dependencies, publish confirm receipts and close only after every root passes. Confirmed failures file a deduplicated Bug under the declared policy. Replaying a previously filed failure reuses its Bug after closure; a later confirmation can file a new Bug. Status lists owners, due dates and overdue confirmations; verification work stays outside lane admission and refinement.

#### Why

Measurements owed after release need an open, visible record and a deterministic response to shortfalls.

#### Decisions

Accepted budgets and the invalid-run policy come from the merge commit. Filing validates the persisted root declarations before any writes. GitHub App receipts supply confirmation history. Local short reservations protect issue and receipt creation; partial relation and close writes can be retried. The coordinator performs the live manual workflow after merge.

### feat(pair): publish reviewed performance workload digests

#### What changed

Pair bot reviews capture declared dependency-free workloads at the reviewed head, record their obligations and contract digests, and publish digest markers from successful reviewer App checks. Discussions preserve the original round's record. Unavailable captures fail closed.

#### Why

Foreman candidate tickets need a reviewer-owned workload digest that agrees with their own recapture. PR-body text cannot establish that binding.

#### Decisions

Reuse the sweep sandbox without dependency installation. Bound capture data in reviewer prompts while hashing the full output. Keep shared digest vectors as data consumed independently by Pair and Foreman. The simulated scenario grades Pair's capture and publication plumbing; reviewer judgement remains unproven by a scripted backend.

## 0.250.0 — 2026-12-03

### feat(measure): judge and publish performance evidence

#### What changed

Judge stored observations with ordered eligibility and interval-statistic rules, publish a versioned public decision through the Foreman App, and preview or republish it with `measure refresh`. Record published ticketed judgements in a durable, deduplicated local results log.

#### Why

Performance evidence needs a deterministic verdict bound to the reviewed workload, accepted budget, current specification, parameters and staging authority before arming can trust it.

#### Decisions

Compare thresholds using exact decimal products and retain every config-valid unit in decisions and logs. Follow #1360's ordered verdict rule and newest-App-check selection contract. Keep private evidence and attempt details out of publications; unavailable budgets and unbounded or unavailable statistic bounds are null. Publication and network reads remain outside the local store lock.

## 0.249.0 — 2026-12-03

### feat(measure): bind performance observations to claimed tickets

#### What changed

Add `measure ticket`, `measure claim` and `measure import` with grant checks, exact-head reviewer digest binding, budget equality, bounded cohorts and idempotent local evidence. Publish observation format 1 and its command-result schemas. Retain private evidence locally for seven days.

#### Why

Performance evidence needs a verifiable connection to its reviewed workload and an authorized read. A pass line in a pull request cannot establish that connection.

#### Decisions

The coordinator starts the repository's measure command; Foreman launches only credential-free capture. Candidate tickets refuse until Pair publishes the trusted digest marker. Confirmation budgets come from the merge commit. Judging, publication and verification issue lifecycle remain separate.

## 0.248.0 — 2026-12-03

### feat(contract): declare performance proof and durable workload budgets

#### What changed

Repositories can declare trusted performance workloads with capture and measure argv and durable budgets. Issues can declare rooted measurement obligations, production confirmations and staging references under contract version 2. Lint validates these declarations; refine lists trusted workloads, checks matching performance and companion plans, and requires a live staging grant on both preview and apply.

#### Why

Performance fixes need measurement proof without changing their issue type or treating a supporting measurement as proof of the whole production boundary. A Bug with unchanged results can retain its bug path with a performance plan and a results characterization plan.

#### Decisions

Staged grant references are audit references. Apply accepts any live covering grant and names its id and revision. Measurement execution, PR budget equality enforcement and post-release verification remain with the measurement consumers.

## 0.247.0 — 2026-12-03

### feat(authority): add scoped measurement and staged verification grants

#### What changed

Founders can grant, list, update, check and revoke `production-measurement` for a named environment and workload, and `staged-verification` for explicit staging reasons. Repository, goal, issue, expiry and revocation bounds still apply. Neither class is included in routine or autonomous roles.

#### Why

Production reads and releases with measurement owed need explicit scoped permission without broadening existing autonomous bindings.

#### Decisions

Keep version-1 stores and legacy receipts unchanged when the optional fields are absent. Scope fields join request identities only when supplied. Mirror the grant vocabulary into Workflow; delegation manifests record intent and grant no runtime permission. Measurement and arming consumers remain separate work.

## 0.246.3 — 2026-12-03

### fix(pair): publish undeclared visual departures as non-blocking notes

#### What changed

Visual QA stores reviewer discrepancies outside declared acceptance details as structured non-blocking observations and discards coverage under undeclared ids. Passed screens display a warning with the departure count, and reviews list up to 16 notes per screen with an omitted count, reducing that cap across screens to fit the complete review body. Private reports retain all observations.

#### Why

Complete declared-detail coverage could remain inconclusive when a reviewer cited an extra departure under its own identifier. Founder decision D2 on #1352 keeps declared details as the criteria and makes other departures visible without holding the PR. Declared-detail coverage and evidence validation remain enforced; older stored results retain their verdicts.

## 0.246.2 — 2026-12-01

### fix(pair): refuse upstream workflow drift before API publication

#### What changed

API publication and dry runs fetch the declared default branch and refuse upstream workflow changes in paths the lane did not change, before writing Git objects or refs. The error names the branch, paths and rebase remedy.

#### Why

A lane head that predates an upstream workflow change can require workflow permission when creating a branch, stranding finished work behind a GitHub 403. Lane tokens deliberately lack that permission.

#### Decisions

Lane-authored workflow changes remain outside the refusal. Missing common history retains the existing GitHub diagnostics. Git transport is unchanged.

## 0.246.1 — 2026-12-01

### fix(pair): require details in Codex merge-base comparison schema

#### What changed

Merge-base Visual QA comparisons emit a strict object schema with every model response property required, including `details`. Reviewers return an empty judgment array when no per-detail evidence is supplied.

#### Why

Codex rejected the previous comparison schema before assessing images because `details` was absent from `required`, leaving successful base captures unavailable for comparison.

#### Decisions

Use the existing strict object constructor for comparisons and keep the ordinary head schema unchanged. Empty judgments leave unmatched findings unknown; unchanged verified regions retain their deterministic pre-existing classification. Stored results, receipts and suppression policy keep their existing behavior.

### fix(ci): allow headroom for shared macOS runner slowdown

#### What changed

Give the `foreman` matrix and `pair` CI jobs 30 minutes each and document the reason for those limits.

#### Why

The host-wide slowdown recorded in #1349 D1 and #1341 exceeded the previous 20 and 15 minute limits. The new limits accommodate the observed slowdown without removing any check. Investigating what loads llm-box remains a founder step.

## 0.246.0 — 2026-11-30

### feat(visual): support atomic generated acceptance companions

#### What changed

Trusted default-branch visual policy can declare up to 20 exact generated JSON acceptance companions with bounded recipe associations. Design lanes include these paths, classification invalidates associated acceptance obligations, and exact-head integrity and recipe-pairing defects withhold delegation.

#### Why

Recipe corrections and their required generated synthetic acceptance output need to pass unchanged consistency assertions in the same commit without a broken interval on main.

#### Decisions

Keep contract version 2 for the optional opt-in. No directory exemptions, application/tooling changes, extra approval or generator execution during classification. Pair review and unchanged repository checks establish synchronization; current-head approval gates remain intact.

## 0.245.0 — 2026-11-27

### feat(visual): require element-specific uncertified design reasons

#### What changed

Design lanes certify every designed element the synthetic fixture can reach with seed-faithful acceptance inputs. Scenario minimization applies only to repeated states of the same element.

A valid uncertified record in a changed design directory reports an acceptance-only defect when at least three entries share a reason after whitespace and case normalization. This withholds delegated approval while preserving the founder approval path.

#### Why

A shared explanation about invented background accounts must not exempt distinct editor forms that the fixture can reach from certification.

#### Decisions

Keep existing formats, lint behavior and contract version 2. Count entries separately, allowing two matching reasons for repeated states of one element; reachability remains a review judgment.

### feat(design): add certified coverage to in-flight products

#### What changed

Authorized design filing and adoption accept products with running lanes or open PRs and reuse their recorded design directory. Open trusted design blockers refuse rearm and hold the required Visual QA check. Merged design scenarios keep the gate held until refresh declares them on the product issue. Watch re-evaluates the same head when blockers or declarations change.

#### Why

A product already in implementation must wait for newly requested design certification and be checked against all its declared scenarios before merging.

#### Decisions

Design holds stay on the attestation path and suppress acceptance delegation. The QA runner publishes the held check, and refresh changes only scenario declarations with a pre-write drift check. The coordinator delivers the merged-design notice after declaring scenarios. Products without design inputs retain their gate fingerprints.

## 0.244.1 — 2026-11-26

### fix(lanes): block arming on failed current-head evidence

#### What changed

Pair merge planning and Foreman rearming refuse recorded failing evidence-plan commands for the PR's current head. Lanes record pass/fail results in the PR's Checks section, pinned to the tested full SHA. A passing rerun clears its command's failure; results for earlier heads do not apply.

#### Why

Passing review and Visual QA previously allowed arming despite a required evidence command failing on the current head. The persisted result now makes the failure visible and blocks both normal arming paths.

#### Decisions

Follow contract version 2's existing PR-body marker approach. This adds no required check or lint rule; direct human merging remains outside this gate. Existing PRs without markers retain their behavior.

### fix(visual): gate lane-armed acceptance PRs

#### What changed

Watch runs the delegated acceptance gate after Pair review succeeds on enrolled acceptance-only PRs, whether auto-merge is armed or unarmed. The gate publishes the required Visual QA result under the existing authority checks. Design approval arming and transient retries retain their behavior.

#### Why

A lane that armed auto-merge before watch evaluated acceptance could leave its PR blocked indefinitely without a Visual QA check.

### fix(refine): catch visual draft mistakes and preserve distinct decisions

#### What changed

Refine apply refuses visual declarations without UI touches, mixed acceptance and code touches, and misplaced Choices markers after dated decisions. Decision dedupe now compares complete normalized headings, preserving distinct summaries and keeping identified decision matching.

#### Why

Drafts should expose visual-gate mistakes and misplaced Choices during refinement. Unrelated decisions on the same date by the same author must not be silently dropped.

#### Decisions

Reuse the visual classifier’s acceptance inputs and non-exempt recipe matching. Refuse misplaced bullets rather than silently moving decision text. Keep existing issue decisions unchanged.

### fix(pair): ignore QA reviews marked for an earlier head

#### What changed

The QA gate ignores a re-attributed review when its well-formed review header names another head. Head comparisons are case-insensitive. Duplicate current-head reviews and malformed markers still fail verification.

#### Why

GitHub can move an earlier review onto a rewritten head with the same tree. Counting that review alongside the current head's review incorrectly blocked approved QA evidence.

### fix(diagnostic): distinguish setup failures from matched reproductions

#### What changed

Add optional `--reproduced-match` fixed-text matching against retained attempt logs. Unmatched nonzero attempts report failed instead of reproduced. Configure per-repository `run_setup` argv in founder-owned diagnostic.json to prepare scratch checkouts once before attempts, with retained preparation logs and blocked outcomes on failure. All diagnostic child steps receive CI=true.

#### Why

Package-manager and missing-database failures can otherwise look like reproduced test defects. Diagnostics need scratch database preparation without hand-written command wrappers.

#### Decisions

Preserve the existing exit-status criterion and command digests when the optional marker and preparation are absent. Preparation uses the existing credential-free boundary, budget and cancellation channel, with an optional request field enabled by the diagnostic CLI. Existing PR-check and Visual QA callers keep their preparation ordering.

## 0.244.0 — 2026-11-25

### feat(design): check mockup values against committed seed exports

#### What changed

Repositories may declare `design.seed_export`. Design lanes read its exact seeded and derived display values, annotate cells and render certified states with seed checks. The renderer refuses all mismatches and records clean checks bound to both input digests. Foreman reports stale or incomplete checks as acceptance-only design defects; uncertified states are exempt.

#### Why

Hand-transcribed seed values created reference-data drift that later appeared as blocking Visual QA findings.

#### Decisions

Keep contract version 2 and existing config explanation output. Pair evaluates rendered cells; Foreman verifies the committed record without a browser. No declared export or no annotations preserves existing behavior. Seed-check records use declaration `state.id`; declarations sharing an id share one entry.

### feat(pair): judge declared data content by presentation

#### What changed

Visual QA scenarios can declare data-bound content by id, kind, location and optional allowed values. Verified value differences become notes only when code confirms a unique declaration, preserved presentation and any value restriction. Presentation defects and undeclared differences retain their existing routing.

#### Why

Seeded values and avatar tints can legitimately differ from the reference while their presentation remains correct. Explicit declarations prevent these differences from becoming blocking findings without hiding presentation defects.

#### Decisions

Keep captures, merge-base comparisons and stored assessment schemas unchanged. Scenarios without declarations use the existing model schema and prompt. Duplicate ids receive no tolerance. Deploy the updated Pair to the QA runner before a repository declares the field; older Pair schemas refuse it.

### fix(lanes): enforce slot and running limits on resume

#### What changed

Resume checks occupied slots and the optional running limit before admission and again under the ledger lock. Capacity refusals preserve exit evidence and attempt credit; existing slot holders are counted once.

#### Why

An exited lane could resume after another issue took its slot, exceeding the configured machine load limit.

#### Decisions

Share plan's occupied issue calculation, including yielded-issue exclusions. Keep route capacity and conflict checks outside this change.

### feat(visual): lead QA failure reports with findings

#### What changed

Visual QA reasons lead with differing-screen and severity counts. Check summaries list findings before unchecked states and changed files. For design states owned by a PR's closing issues, a merge-base wait expiry says the base cannot reach the designed state. Coordinator event guidance reads QA review findings before classifying a failure as tool-attributable.

#### Why

Baseline context obscured real visual findings and made a findings failure look like a tool failure.

#### Decisions

Keep serialized formats, verdicts, pre-existing classification and override eligibility unchanged. The founder updates the trusted QA Pair copy after release to adopt the findings text.

## 0.243.1 — 2026-11-25

### perf(visual): record replay phases and copy seed files concurrently

#### What changed

Visual QA records replay setup, capture, expired-wait and cleanup timings, alongside diagnostic checkout, seed copy and total durations. Unavailable base captures retain their available timings in fallback rounds. Verified seed files copy with concurrency bounded at eight while every replay keeps its own checkout and seed.

#### Why

Phase records expose slow replay costs without reading diagnostic directories. Bounded seed copying reduces serial overhead while retaining the current isolation and degraded-baseline behavior.

#### Decisions

Update the installed qa_replay.pair and QA Pair copies with the matching closed manifest schema. The coordinator measures the first live five-scenario run after merge against the 15-minute target and files a follow-up if needed; this lane has no reference runner or diagnostic account.

## 0.243.0 — 2026-11-25

### feat(visual): scope design scenarios to their product issue

#### What changed

Design scenarios can name their owning product issue with an optional positive integer `issue`. Refinement and PR Visual QA select scenarios for the issue being built; default-branch QA defers designs while their owner remains open. Designers record ownership for every new scenario.

#### Why

Staged designs must not require an earlier product issue to implement states belonging to a later issue. Existing declarations without ownership keep their behavior.

#### Decisions

Keep scenario format version 1. Deploy the updated Pair validator before design workflows write the new field. Pass the current issue number through both refinement structural contexts, as authorized by the coordinator.

### feat(lanes): retire stopped lanes for fresh refinement

#### What changed

Add `foreman retire` with founder or delegated `recovery-followup` authority and a dry run. Retiring a stopped lane records its abandoned transition under the ledger lock and in the journal, preserves attempt lineage, and releases the issue for fresh refinement and launch. Reconcile skips abandoned lane outcome rulings.

#### Why

A stopped lane previously kept its open issue running in the planner until someone edited the ledger by hand. A supported command applies the decision with the same locking and audit trail as other ledger changes.

#### Decisions

Reuse the existing abandoned state and journal shape. Keep attempt budgets unchanged and refuse running lanes, closed issues, open closing PRs and missing authority.

## 0.242.1 — 2026-11-25

### fix(lanes): hand decision questions through lane results

#### What changed

Lane results accept structured decision questions. Foreman validates and stores them locally, and reconcile proposes append-only issue-write actions with stdin text. Founder-owned questions require coordinator authority classification. Standalone Pair keeps its direct issue-body workflow.

#### Why

Lanes cannot write tracker issues through the credential relay. Returning structured questions preserves the request for coordinator execution without granting lanes tracker access.

#### Decisions

Keep issue-write and the credential boundary unchanged. Add optional result, ledger and reconcile fields without a format version bump. Retain questions locally while omitting them from lanes and handover output.

Confirmed closing merges settle retained questions, and removing a lane prunes its question rows. Rendered lane text neutralizes Foreman markers. Duplicate checks ignore trailing machine metadata and recognize the existing coordinator-owned fallback for covered founder questions.

## 0.242.0 — 2026-11-25

### feat(authority): delegate main revert choices with re-landing evidence

#### What changed

Add the main-revert authority class and decide --reland. Delegated revert decisions require a marked open incident and an open non-incident re-landing issue natively blocked by it. Decisions retain a separate Reland evidence line and an identity including that issue.

#### Why

A coordinator with full delegation can choose a revert to restore main while preserving the reverted work for a later landing. Founder decisions and repair PR check protections remain in place.

#### Decisions

Use the existing authority, role, decision and ruling notice paths. Reject incomplete evidence, keep existing marker identities unchanged, and reconcile recorded retries even after the re-landing issue closes.

## 0.241.2 — 2026-11-25

### fix(lanes): let lanes and coordinators mark draft PRs ready

#### What changed

Allow `gh pr ready <selector>` through the relay only for the registered issue's same-repository PR. Add `foreman pr-ready` with a dry run, JSON output and successful current-head Pair review requirement.

#### Why

Draft PRs with completed evidence could stall because a lane could not mark its PR ready and the coordinator had no command for that transition.

#### Decisions

Carry the optional issue number in the founder-owned lane registry; records without it retain existing operations but cannot mark ready. Resolve a selector before writing with its numeric PR id. Coordinator writes use the Foreman App and honour a configured reviewer App id.

## 0.241.1 — 2026-11-25

### fix(lanes): scope route exhaustion by role and harness

#### What changed

Route exhaustion marks isolate designer and implementer roles and their harnesses. Startup failures after launch, resume or notify and watched exits all use the issue’s role and the recorded harness. Capacity includes a designer report when configured. The founder can preview or clear a role’s route marks with `capacity-clear` after a provider reset, preserving lane failure history.

#### Why

A designer usage limit previously blocked implementer launches on the same route name, and early provider resets required hand-editing local state.

#### Decisions

Keep version-1 legacy marks readable as implementer marks on any harness. New marks use nested role and harness scopes. Clearing removes every matching scope and reports the strongest removed mark; plan and capacity conservatively apply every harness for the role. Downgrading after scoped designer marks is unsupported.

## 0.241.0 — 2026-11-25

### feat(pair): add hover and keyboard interactions to visual replay

#### What changed

Reviewed recipes and bounded reviewer sessions can hover named targets, move keyboard focus and press an allowlisted key before later screenshots. Replay manifests and assessments retain the new request shapes; interactions require video for passing assessment.

#### Why

Visual QA can certify hover popovers and keyboard focus rings without clicking their triggers or adding supporting screenshots for each key.

#### Decisions

Keep interactions as standalone requests with optional selector maps and a fixed nine-key allowlist. Establish keyboard modality before focusing and verify `:focus-visible`, including after pointer input. Existing recipes and manifests retain their meaning.

### fix(visual): remove exempt paths from scenario obligations

#### What changed

Visual QA ignores files matched by exemptions with nonblank reasons when finding UI and shared areas. Exempt-only changes owe no scenarios; mixed changes still owe the matching areas’ recipes. Explicit scenario declarations and acceptance input checks remain effective.

#### Why

Generated clients, tests and other exempt files inside UI globs incorrectly required unrelated visual replays. The same filtering also removes false visual readiness gaps during refinement.

## 0.240.0 — 2026-11-25

### feat(watch): run delegated gates for approved acceptance heads

#### What changed

Watch runs the shared visual gate for enrolled unarmed acceptance-only heads after Pair succeeds. Covered designs record their decision, arm the exact head and publish Visual QA. Held gates emit `acceptance-gate-held` once per head; transient contention retries up to five polls.

#### Why

Approved design PRs can progress under existing grants without waiting for the coordinator to notice. Uncovered or refused approvals identify the founder step still owed.

### fix(planner): include held prerequisites in selected goals

#### What changed

Coordinator holds add linked local prerequisites and their dependencies to selected goals. Issue creation can hold its target in the same recoverable command. Reconcile surfaces unheld blockers outside a goal for a coordinator ruling.

Merged PR fallback evidence now respects closing references, preventing design PRs from completing the product lane they name in their branch. Resume and notify apply that same rule to their candidate PRs, so an unrelated merged design PR cannot block a handed-back product lane.

#### Why

Goal-scoped sessions could stall after filing prerequisites, and a merged design PR could incorrectly mark a handed-back product lane merged.

#### Decisions

Native links alone do not widen issue goals. Explicit exclusions still win. PRs with no closing references keep the existing branch fallback. Existing incorrect ledger records are not repaired.

## 0.239.1 — 2026-11-25

### fix(pair): make author screens optional for regression-only scenarios

#### What changed

Refinement accepts the explicit `Rendered element: none (regression check)` continuation and refuses common unmarked no-change claims. Pair makes author Screens optional when every declared scenario across all closing issues carries that marker. Any included regression capture must identify its scenario and viewport with a Regression check label.

#### Why

UI-classified backend changes can require regression replay without changing anything rendered. Before and After author captures of unchanged screens misrepresent the change and add no evidence.

#### Decisions

Keep missing, mixed and unmarked declarations subject to the existing Screens requirement. Parse attached continuations in Choices made, including dated subsections and ignoring fences, independently in Foreman and Pair. Independent Visual QA replay and assessment remain unchanged.

Contract §7 records the regression-only exemption and labelling rule. This relaxes the Screens requirement without changing schema fields or lint rules, so contract version 2 stays unchanged.

## 0.239.0 — 2026-11-25

### feat(recovery): delegate exhausted recovery follow-ups

#### What changed

Attempt budgets expose `attempts_exhausted` when automatic and delegated credit are spent, excluding host limits, unresolved starts and invalid recovery claims. The coordinator can record a changed-premise replacement or independent split through `decide --action recovery-followup` before filing it, inside or outside a recovery stop. Appending its receipt through `issue-write --append-decision` refuses.

#### Why

Covered recovery follow-ups previously parked for the founder after attempts ran out. The coordinator now follows existing authority checks while dropping work stays founder-only and replacements retain the exhausted lineage's budget.

#### Decisions

Keep the output version by adding an optional schema property that producers always emit. Reuse the existing decision authority enforcement and replacement lineage rules; add no retry credit or launch behavior. Exhausted-work choices require an own past lane attempt and continue existing decisions or replacement holds across restarts instead of filing another replacement.

## 0.238.0 — 2026-11-25

### feat(visual): record merge-base evidence for QA overrides

#### What changed

Cleanup failures retain their replay stage and head verdict. Base-stage failures permit explicit retries on the same head. Failed assessments record bounded per-detail base evidence; delegated overrides admit only evidenced cleanup failures or wholly pre-existing findings.

#### Why

An override must distinguish a tool failure or a gap already on the base from a new defect in the pull request.

#### Decisions

Base detail judgments reuse the existing reassessment call, capped at 64 findings. The ordinary assessment verdict stays unchanged. Unsettled failed assessments supply no override evidence. Gate refreshes recheck the latest failed receipt and its base capture so retained overrides cannot hide new findings. Cleanup and per-detail evidence remain private ledger fields. Base cleanup failures currently follow failed head assessments and still refuse cleanup overrides. The trusted QA copy needs updating after the Pair release.

## 0.237.0 — 2026-11-25

### feat(lanes): delegate bounded retries after host recovery

#### What changed

A coordinator with retry-extension authority can retry a lineage at the host-failure limit after recording a host-recovery ruling matching its current host-failure count. Launch, resume and planning use the same credit. The ledger records delegated host retries, including those with automatic attempts left.

#### Why

A recovered host should not require founder intervention while a coordinator has fresh authority and bounded retry credit. Host retries share the existing grant allowance or per-issue lineage cap and never refund past charges.

## 0.236.0 — 2026-11-25

### feat(authority): delegate reversible product choices with founder notices

#### What changed

Add opt-in `product-choice` authority for reversible product trade-offs within an issue’s Goal and Done when. Matching parked questions can be answered under a fresh grant or autonomous role. Live verified answers return a stable founder notice for delivery through the deduplicated alert path, including retries and label-gate failures. Product-choice receipts cannot be appended outside `decide`.

#### Why

The coordinator can settle an agreed product trade-off without blocking work, while the founder receives the choice afterwards. Dropping work, new commitments beyond the issue and business direction stay reserved under `product`.

## 0.235.0 — 2026-11-24

### feat(pr-close): delegate superseded PR closure through authority grants

#### What changed

Add the `pr-closure` authority class, including autonomous roles and Workflow vocabulary. Delegated PR closure records its decision and receipt, disarms auto-merge, rechecks the target and running ownership, then closes without merging. Dry runs validate the same inputs without writes.

#### Why

Coordinators with current delegated authority can retire superseded pull requests without a founder disarming them manually. Founder closure and running-lane protection remain available.

## 0.234.0 — 2026-11-24

### feat(authority): cap role retries per issue lineage

#### What changed

Autonomous role bindings allow diagnosed retry extensions with a default cap of 2 per issue lineage. Founders can set a positive `--retry-cap`; authority show reports the resolved cap. Replacements and replacement bindings retain spending, while unrelated issues have separate budgets.

#### Why

Long-lived role authority needs finite retries without a shared allowance that drains across every issue. Individual grants retain their existing lifetime allowance and receipts.

## 0.233.0 — 2026-11-24

### feat(authority): report effective roles and upgrade class changes

#### What changed

Readiness names the role supplying each covered action and proposes one repository routine binding when coverage is missing. When an expired autonomous repository binding needs clearing before a routine binding can be set, the proposal describes that prerequisite. Authority show summarizes repository-wide classes, their binding or grant source and earliest expiry. Upgrade compares live bindings' role classes across CLI versions and reports additions and removals without blocking installation.

#### Why

Coordinators and founders need a concise account of delegated authority and a repository-wide setup proposal that covers prerequisites as well as the selected goal.

## 0.232.0 — 2026-11-24

### feat(visual): delegate repeated QA tool-failure overrides

#### What changed

Add `visual-qa-override` authority and `visual-gate --override tool-failure --bug <ref>`. Eligible UI heads record a closing-issue decision and carry a head-and-policy-bound override to the protected Pair QA gate. Dry runs report eligibility without writes. Pair review, reviewer approval, issue holds and failing QA evidence remain enforced.

#### Why

A coordinator with authority can resolve repeated failures attributable to QA tooling without a founder bypass. The open tool Bug and authority receipt make the decision auditable.

#### Decisions

Follow founder D1: cleanup failures and pre-existing findings remain refused pending #1288. Only the four documented tooling reasons qualify. The founder updates the trusted QA copy after release before the first live override.

## 0.231.0 — 2026-11-24

### feat(authority): bind routine and autonomous roles to owners or repositories

#### What changed

Founders can set, renew and clear role bindings in their private authority store. Checks resolve current role classes, preserve repository precedence and grant exceptions, and return receipts used by decisions, issue operations and visual acceptance. Show lists bindings and renewal reminders; readiness reuses coverage.

#### Why

One confirmed role replaces repeated per-class grants across repositories while preserving the lane boundary and reserved founder actions.

#### Decisions

Bindings are separate optional version-1 records. Repository records, including expired or cleared bindings, hide owner bindings. Autonomous excludes retry extensions pending the per-issue cap. Older readers refuse stores holding bindings; stores without bindings retain their serialized shape.

### fix(lanes): share recovery replacement attempt budgets automatically

#### What changed

Plan, plain launch and queued launch derive recovery replacement lineages from the coordinator's filing marker. A launch records the derived replacement link, so later spending stays shared across replacements and split branches.

#### Why

A replacement could previously start with three fresh attempts unless the coordinator supplied `--replaces`, allowing repeated replacements to bypass the lineage limit.

#### Decisions

Use the existing tracker marker outside fenced code. Conflicting markers or links refuse admission. Unmarked prerequisites retain independent budgets, and explicit `--replaces` keeps its native relation checks.

### fix(coordinator): repair recovery replacement enforcer classification

#### What changed

Express the recovery replacement rule as the same prohibition in the delegated recovery playbook and its enforcer table. Each split branch still carries the recovery replacement line, enforced by `foreman launch`.

#### Why

The positive instruction in the table failed the coordinator prohibition classification check on main.

## 0.230.0 — 2026-11-24

### feat(authority): refuse covered founder notices and approval requests

#### What changed

Blocked-step founder notices and approval requests require an action class and refuse when authority covers that class for the issue. Grantable classes require an issue; reserved classes may use a PR alone. Results report authority decisions, including dry runs. Other notice causes and approval modes reject the new flag.

#### Why

Delegated calls must not pull the founder into a notice or approval request when the coordinator can act under its covering authority.

#### Decisions

Reuse the authority evaluator and class parser used by founder-question parking. Keep persisted notice and approval records unchanged, and update coordinator call sites to pass the underlying class.

## 0.229.0 — 2026-11-24

### feat(authority): allow every grantable class for up to 365 days

#### What changed

Every grantable authority class, alone or mixed with others, accepts an expiry up to 365 days after issuance or renewal. Adding classes no longer requires shortening an existing expiry. Readiness and reminder renewal commands propose 365 days.

#### Why

Unattended supervision should not require monthly founder renewals. Existing version-1 grants keep their recorded expiry, including revoked grants; no migration is needed.

## 0.228.0 — 2026-11-24

### feat(design): adopt hand-filed designs under delegated authority

#### What changed

Add design adoption with founder or product-scoped grant authority, generated lanes, verified trust and blocker repair. Refinement reports adoption commands for untrusted design candidates, including unlinked markers excluded from the normal plan. An adoption attempt without a write releases the next refinement attempt while lanes run. Design filing accepts stopped product lanes while retaining running and reserved lane gates.

#### Why

Hand-filed designs need a safe path into launchable work without manual label changes. The new design-adoption class also lets the coordinator authorize a second design while preserving separate design PR approval.

## 0.227.0 — 2026-11-24

### feat(coordinator): default availability to AFK

#### What changed

Coordinator context resolves availability from explicit `--interactive` or `--afk`, then founder-local `coordinator.json`, then AFK, reporting the source. Entry translates requests for interactive supervision and forwards explicit availability flags. Compaction recovery reloads availability from context.

Default-sourced AFK reports initial readiness gaps once and continues supervision, parking uncovered calls. Explicitly selected AFK retains its startup readiness gate and Codex AFK still requires a persistent command session.

#### Why

Unattended supervision should be the default, including after compaction, while founders can opt into interactive supervision for a session or persistently through configuration.

### fix(doctor): require lane statuses write only where declared

#### What changed

Add `lanes.commit_statuses`, defaulting to false. Doctor requires statuses write only when declared, and explains when the permission is not required. Unavailable configuration keeps the existing requirement.

#### Why

Repositories whose lanes never post commit statuses should pass the scope check without an unnecessary permission grant.

#### Decisions

Keep contract version 2: the key is optional and all previously conforming configurations remain valid. Repositories whose lanes post commit statuses must declare `lanes.commit_statuses: true`; updating other repositories remains a human step.

## 0.226.3 — 2026-11-24

### fix(lanes): detect invalid relay configuration before charging attempts

#### What changed

Launch preflights relay configuration before reserving an attempt. Relay configuration exits before harness startup are recorded as uncharged boundary failures within the shared host failure cap. Upgrade checks compatibility first in phase two, and doctor names invalid relay configuration with its setup fix.

#### Why

A broken relay environment must not consume implementation attempts or remain silent across an upgrade. Older binaries refuse the new persisted `relay_config` failure kind; already charged attempts are not refunded.

## 0.226.2 — 2026-11-24

### fix(authority): refuse parking grant-covered founder questions

#### What changed

Founder question parking requires an action class or an explicit session deferral. A covering grant refuses parking in dry runs and live writes. Uncovered questions retain their class so a later matching delegated answer can resolve them.

#### Why

Coordinators parked decisions the founder had already delegated, then could not answer those founder-owned questions under their grant.

#### Decisions

Hidden section markers preserve the existing heading grammar and class-less append identities. Older unmarked questions remain founder-only. Section insertion keeps parking markers with their question, including when Choices made ends the body.

## 0.226.1 — 2026-11-24

### fix(ledger): attempt acquisition after reclaiming a stale lock

#### What changed

Lock acquisition immediately attempts an exclusive open after reclaiming a provably dead stale owner, even when reclamation consumed the waiting budget. The reclaim guard is released before that attempt; live and unknown owners still time out as before.

#### Why

Filesystem work under shared-suite load could exhaust the watch lock's acquisition budget, causing a timeout after the stale lock had already been removed. A zero-budget regression case now reproduces that boundary deterministically without increasing deadlines or retrying checks.

### fix(pair): clear pending resolution state with the final reply

#### What changed

Posting the last resolution reply removes the pending list and any stale publication error before saving the job record. The finished-round polling test waits for the pending field to be absent.

#### Why

Two consecutive writes briefly exposed an empty pending list, causing an intermittent assertion failure in the main check workflow.

#### Decisions

Clear the completed publication state in the reply's existing write. Partially posted lists continue to retain only the unposted entries.

## 0.226.0 — 2026-11-23

### fix(pair): settle visual chrome, wrapping and placeholder tolerances

#### What changed

Visual QA records control shadow, border and neutral-fill differences as notes when apparent state is preserved. Text wrapping becomes a note only for confirmed tolerated font size or width drift without truncation, clipping or overflow. Loading placeholder fill, gradient, shimmer and animation become notes. Missing and extra dividers keep blocking, as do apparent-state changes and broken wrapping.

#### Why

These rules settle the remaining control, wrapping, divider and placeholder findings after the existing human visual tolerances, using deterministic discrepancy routing rather than prompt guidance alone.

### fix(visual-qa): capture degraded merge-base baselines after wait expiry

#### What changed

Replay waits are bounded by 30 seconds and the remaining session budget less the cleanup reserve. Merge-base replays can continue capturing after wait expiry and record degraded wait names. Foreman uses those captures for existing regional comparisons and records degraded baselines in QA rounds and run reasons. Head replays remain strict, and other failures keep their existing handling.

#### Why

A redesigned screen can wait on markup absent from the merge-base. Capturing after that bounded wait lets unchanged shared regions remain pre-existing warnings while changed regions still produce new findings.

#### Decisions

The run-only replay flag and optional manifest field ship together. Degraded captures serve only the merge-base comparison; a failed or refused reassessment retains the original head result and an unavailable baseline reason.

### feat(visual-qa): overlap assessments with replay capture

#### What changed

Visual QA runs one replay alongside up to two assessments. Failed head assessments queue their merge-base capture ahead of the next waiting head replay. Final rounds are recorded in screen order and published as one complete set.

#### Why

The replay slot can capture the next screen while the model judges existing evidence, reducing idle time in a round. Stops drain in-flight work, retain the completed prefix of rounds and leave unrecorded screens for the next run.

#### Decisions

Keep scheduling inside the command with its existing dependency interfaces. Any replay cleanup failure takes precedence over other stops, preserving the terminal hold on the head; other failures retain screen-order precedence. Carry, reuse, incremental assessment and baseline comparison retain their current inputs and compatibility fallbacks.

### fix(ci): make recurring real-process test failures deterministic

#### What changed

Gate diagnostic budget expiry on observed output and a running detached descendant.
Publish the stdout harness status atomically and wait for publication without a deadline.
Disable automatic git housekeeping in seed fixtures and tolerate vanished directories during cleanup.

#### Why

These tests repeatedly failed under runner load or on Linux because their synchronization and cleanup raced with the processes they exercised. Deterministic seams reproduce each mechanism while retaining the existing behavior assertions and two-second stdout writing window.

### docs(ci): narrow full checks to shared test support

#### What changed

Require the full `pnpm check` for test support used by more than one test file, the hermetic import, the serial file list and the test runner. Other test support changes run the test files that use them with the existing runner commands.

#### Why

Single-test helpers do not affect the whole suite. Counting their test-file users with `git grep` avoids unnecessary full checks without maintaining a separate shared-helper list. The other full-check triggers and the `check` on `main` backstop remain unchanged.

## 0.225.0 — 2026-11-23

### feat(visual-qa): measure finding churn and support incremental rounds

#### What changed

Classify later-round blocking findings against the prior assessed screen using stored pixels, without a model call or verdict change. Add read-only `visual-churn` backfill and optional default-off `visual_qa.incremental_rounds` policy.

#### Why

Measure how often later Visual QA rounds discover unchanged findings before a founder chooses whether to enable incremental review.

#### Decisions

Keep all repository settings unchanged. Fail closed on uncertain comparisons, reopen claimed fixes with unchanged pixels, and retain blocking structural/content findings outside changed regions. Existing stored results remain readable; older helpers fall back to full assessment. Older schemas cannot read new results carrying `churn`.

### docs(ci): narrow checks before the first lane push

#### What changed

Apply the same local check rule before every PR push: format, lint, typecheck and covering test files, including any earlier failures. Keep the full check for shared foundations, exported signature changes and rebases that bring in changes to the same files.

#### Why

Full local suites delay lanes under load without catching the failures seen on main. The main check remains the health backstop and release gate.

## 0.224.1 — 2026-11-23

### fix(lanes): leave tooling boundary refusals uncharged

#### What changed

Credential relay validation refusals name the rejected rule without echoing inputs. Optional relay-owned records let watch exempt unresolved current-attempt refusals and broker failures. Pair helper `getcwd: Permission denied` exits also use the existing uncharged failure budget. Lanes and resume expose the kind and optional rule, and resume asks the lane to correct the rejected call. Pair implement instructions pass bodies on stdin.

#### Why

Deterministic tooling boundaries were spending attempts intended for implementation failures, while generic relay messages hid the correction needed. Tooling failures now share the existing five-failure cap and founder retry requirement. Later success clears that operation's refusal; older ledger rows keep their budgets. Founder setup and real-account post-rollout checks are documented.

### fix(pair): tolerate visual QA implementation details

#### What changed

Visual QA records layout-preserving responsive drift, font size differences of at most 2px, decorative neutral tones, equivalent date and number formatting, and loading bar sizes in notes. Broken layout, semantic colour, wrong icons or copy, changed fields and placeholder structure continue to block.

#### Why

Cosmetic differences accepted by the founder were costing implementation rounds. Deterministic routing preserves the observations for review without blocking on those details, while stored assessment and publication formats stay unchanged.

## 0.224.0 — 2026-11-23

### feat(lanes): restore provider implementer fallbacks

#### What changed

Remove the temporary provider-route guard from capacity, plan, launch, resume and notify. Provider routes use normal credit checks and the existing routed-account identity refusal. Document the required repository-pin and routed-account rollout before upgrading.

#### Why

The repository binding and separate routed account now provide the credential boundary needed to restore implementer fallbacks when primary capacity is exhausted.

## 0.223.0 — 2026-11-23

### feat(lanes): isolate provider routes in a routed account

#### What changed

Provider-route lanes select a separate configured OS account for their entire lifecycle. Routed model files accept only the provider key, the relay admits the routed caller with the existing repository pin, and doctor requires routed isolation for repositories declaring fallbacks. Setup documents provisioning, manual refresh, rollout and cross-account checks. The provider-route guard remains in place.

#### Why

Primary Claude subscription tokens and Codex logins must be inaccessible to provider-route models while primary authentication and normal parallel admission remain unchanged.

## 0.222.0 — 2026-11-23

### feat(relay): bind requests to each lane's launched repository

#### What changed

The credential relay checks the nearest registered broker ancestor and refuses requests for another repository before minting a token. Missing binding configuration fails closed. Broker startup registers its process identity and cleans it up on exit; doctor registers temporarily and checks positive access plus an unassigned-repository refusal.

#### Why

Keeping tokens outside the lane account did not stop lanes naming another broker-allowlisted repository. Founder-owned bindings constrain requests across primary Claude, Codex and routed lanes. Setup documents the shared installation rollout, real-machine founder checks and accepted same-account planting residual.

## 0.221.3 — 2026-11-23

### fix(relay): preserve repository context for repo view

#### What changed

The lane credential relay client supplies the resolved repository to `gh repo view` when no positional repository is given and preserves explicit repository arguments. It starts sudo from `/` to avoid shell startup warnings for unreadable lane working directories.

#### Why

The relay runs gh in an empty directory, where `repo view` cannot infer the checkout's origin. Pair review and landing depend on this command to resolve their repository.

## 0.221.2 — 2026-11-23

### fix(lanes): isolate lane tokens behind a credential relay

#### What changed

Add a separate-account relay for allowlisted gh operations and fetch-only Git transport. Broker relay rollout denies lane-user token requests. Doctor checks the relay boundary, and launch, resume, notify, capacity and planning exclude provider routes until a later guard-lifting change.

#### Why

A lane model could request and print its broker token, sending the value to its provider. Token custody now belongs to a deterministic relay account after founder rollout.

#### Decisions

Preserve legacy broker callers until relay_user is configured and report incomplete rollout as missing. The provider-route guard is unconditional. Refuse gh jq environment reads as well as debug flags and file inputs. Real account setup and private-repository fetch/doctor checks remain founder rollout steps.

## 0.221.1 — 2026-11-23

### fix(pair): tolerate rendering noise in pre-existing Visual QA findings

#### What changed

Merge-base finding regions match when at most floor(1%) of their pixels differ and no RGBA channel differs by more than 16 levels. Fresh assessments and stored-report validation use the same comparison. The head coordinates keep priority; shifted matches still require a unique placement within 64 vertical pixels.

#### Why

Minor rendering noise in unchanged UI could keep pre-existing findings blocking. The deterministic tolerance exempts those findings while visible changes and ambiguous shifted matches remain blocking.

## 0.221.0 — 2026-11-23

### feat(pair): support Codex models for Visual QA review

#### What changed

Visual QA accepts supported Codex reviewer models alongside Claude opus and sonnet. Codex receives staged images and a typed structured-output schema, receives JSON inline with file-reading and external tools disabled, runs with read-only sandboxing and its QA account login, and records its model and credential provenance. Passing Codex reports publish approval and satisfy the Visual QA gate.

#### Why

The founder can switch Visual QA away from Claude when its usage allowance runs out, using the existing account and machine role configuration.

#### Decisions

Reuse Pair's model table and effort validation. Keep Claude authentication unchanged, refuse unsupported models and mismatches, and retain compatibility with stored Claude reports. Live QA-account login is a founder provisioning step.

## 0.220.0 — 2026-11-23

### feat(authority): delegate design PR approval through product-scoped grants

#### What changed

Added the optional `design-approval` class with a 30-day expiry limit. Visual gate records exact-head design decisions on the product issue, arms squash auto-merge with the expected head, then publishes the passing Visual QA check. Arming honors repository pause, issue holds, auto-merge policy, competing design PRs and external disarm; refusals publish no passing gate. Rearm retains its design skip. Routine readiness reports design coverage as informational.

#### Why

Founder-issued grants let an AFK coordinator land Pair-approved designs that block product work while preserving the founder path when no grant covers the product.

#### Decisions

Reuse the existing delegation attestation shape with separate class-bound decision markers. Arm through the same authority-checked gate before its passing check, so snapshot check publishers do not authorize design merges. Routine actions and proposals stay unchanged. Keep Workflow publisher action lists and reference catalogues consistent with Foreman. The existing vocabulary checks pass at the base and fail after adding the new action, so their reference updates are required to fix a regression caused by this change.

### feat(pair): tolerate visual spacing and size drift up to 8px

#### What changed

Visual QA records verified spacing, offset, margin, padding and size drift of 8px or less in notes. Larger or unmeasured drift and position, element, content, icon and layout discrepancies keep blocking regardless of severity.

#### Why

Small pixel differences should not consume implementation and review rounds when a person would accept them.

#### Decisions

Use a fixed inclusive 8px threshold after evidence validation. Model-reported kind and magnitude drive deterministic routing and are removed before storage, preserving existing publication and gate interfaces.

### fix(coordinator): restore the core skill size budget

#### What changed

Move the uncovered authority-call procedure verbatim from the coordinator core into a linked playbook section. Keep the design-approval table row and Acceptance-only merge link in the core.

#### Why

The rendered core exceeded its existing size budget after design-approval guidance was added, failing main check. The move restores headroom without changing policy or the budget.

## 0.219.0 — 2026-11-22

### feat(visual): carry unchanged passing QA scenarios across PR heads

#### What changed

Visual QA carries clean passing verdicts from the most recent assessed PR head before replay when covered paths, acceptance inputs and the verified merge-base are unchanged. Pair validates and copies the evidence under the new head's declaration and publishes its origin. Changed, nonpassing or uncertain scenarios use replay and assessment.

#### Why

Repeating passing scenarios on repair pushes spends browser and reviewer capacity without examining changed inputs.

#### Decisions

Capture manifests preserve the original head and timestamps. Stored validation verifies the source chain and copied evidence; older installed helpers fall back to replay. No ledger or command-result format changes are needed.

## 0.218.3 — 2026-11-22

### fix(lanes): recover Claude designer usage-limit exits

#### What changed

Recognise Claude's observed 5-hour usage-limit refusal, including final error results, and resolve its named-zone reset time from the injected observation clock. Use the next occurrence within five hours, otherwise the most recent occurrence, so delayed observation does not create a day-long route outage. Existing route exhaustion and uncharged recovery rules now apply to those designer exits. AFK coordinators record a founder notice naming the goal, running lanes and next owed step before going quiet on their own usage limit.

#### Why

Claude designer exits were classified as unknown, leaving goals stalled until a founder returned after the reset. Alternative design and Visual QA routes remain the separate assessment in #1209.

## 0.218.2 — 2026-11-22

### fix(pair): reserve replay cleanup time before waits expire

#### What changed

Visual QA waits leave a cleanup reserve of 60 seconds, capped at one quarter of the session budget. Browser close can use the reserve to finalise recordings, preserving the original wait timeout and cleanup status `done` after a long capture.

#### Why

A failing merge-base wait could spend the full session budget, then exceed the five-second recording close budget and replace its timeout with `cleanup_failed`.

#### Decisions

Apply the reserve independently of recording settings at both runner and browser-driver deadlines. Keep the recipe cleanup bound at five seconds so the larger browser close budget fits within the diagnostic cleanup grace. Synthetic browser timing proves the budget allocation; real Chromium finalisation timing remains for coordinator validation after release installation.

## 0.218.1 — 2026-11-22

### fix(pair): abort held requests before replay cleanup

#### What changed

Visual QA replay removes any remaining request rules and aborts their held requests before stopping tracing and closing the browser. A failed wait keeps its original timeout outcome, and cleanup emits no synthetic release evidence.

#### Why

A failed capture could stop before its release steps, leaving browser close blocked on held requests and replacing the original failure with `cleanup_failed`.

## 0.218.0 — 2026-11-21

### feat(goal): include design blockers in selected goals

#### What changed

Open design issues that block their selected open product issue join the effective goal as supporting prerequisites for every selector kind. Fresh goal resolution includes designs filed during a session without changing its selectors.

#### Why

A product goal must be able to launch the design work that unblocks it without the founder widening the goal by hand.

#### Decisions

Keep targets selected-only, preserve existing prerequisite order and exclusions, and add only the matching design issue without traversing its blockers. Design acceptance and authority gates are unchanged.

## 0.217.0 — 2026-11-20

### feat(visual): report changed parts no owed scenario checks

#### What changed

Visual QA can list changed UI files linked to screens outside the owed scenarios. The founder-channel text helper links files to scenario acceptance details; Foreman checks exact membership and publishes bounded advice beside designed states not checked.

#### Why

A passing Visual QA result should show which known application screens its scenarios did not cover. The advice works for web and React Native without changing scenarios, verdicts or conclusions.

#### Decisions

Successful answers use a private head/input cache. Dry-run misses and helper failures omit advice. Install the updated Pair schema on QA, lane and operator accounts before deploying Foreman to repositories with scenarios.

## 0.216.0 — 2026-11-20

### feat(pair): let Visual QA recipe checks hold or fail a request and wait on a named condition

#### What changed

A reviewed recipe check can declare named request rules (`routes`) that hold, abort or fulfill an application request, and named wait conditions (`waits`) on a selector becoming visible or hidden. The new `route`, `release` and `wait` capture steps apply them in order. As a result, loading placeholders and failed-request panels can be captured and certified like any other scenario. `qa-replay.mjs plan` refuses unknown names, paths outside the application origin, body files outside the recipe directory and malformed entries before any launch. Reviewer sessions cannot add, change or release a rule. The manifest records each step as evidence, and assessment validates that evidence and compares it for pass reuse. The design skill now certifies loading and failure states through these steps.

#### Why

Visual QA could only capture a page after every request had settled. A pilot added loading and failure states that the gate could not check.

#### Decisions

- A rule matches one exact normalized path for any method or query. `fulfill` takes a status from 200 to 599 and an optional body file, whose extension sets the content type.
- Releasing a rule that matched no request fails the capture, so a check cannot certify a loading state that its page never requested.
- A wait checks the first element that matches its selector. It runs within the remaining session budget, and expiry is `timed_out` with `Wait condition expired: <name>`.
- Reviewer sessions may still request a `wait`, because a wait changes no application response.
- The capture worker handles `close` without queuing it behind a running wait, so cancelling a session does not stall cleanup.

## 0.215.0 — 2026-11-20

### feat(visual): report pre-existing QA findings in handover

#### What changed

Record each pre-existing PR Visual QA finding by scenario and acceptance detail in the local ledger. Handover groups these warnings by scenario with their correction, review link and first/last-seen dates. Repeated reports refresh the same record; the list keeps the 200 most recently seen findings.

#### Why

Recurring warnings need one durable founder-visible record without changing QA gates or automatically filing issues.

#### Decisions

Keep recording best effort and compatible with older ledgers and publication answers. Records remain repository-wide and are neither retired nor backfilled. Installed QA and delegated publication Pair copies need updating before live recording is available.

## 0.214.0 — 2026-11-19

### feat(visual): report designed states that QA did not check

#### What changed

Design directories can record uncertified reference images in `uncertified.yml`. Foreman carries those states through pinned evidence, JSON plans and visual attestations. Pair lists them separately in QA reviews and check summaries without changing verdicts. Design classification reports unrecorded changed images and invalid records.

#### Why

A passing QA result should identify designed states outside its certified coverage.

#### Decisions

Keep all new fields optional and preserve output for pulls with no listed states. Install the updated Pair schema on QA, lane and operator accounts before Foreman reads records in enrolled repositories. Records and rendered sections are bounded.

Output JSON is bounded per writer, carrying `uncertified_omitted` for valid states beyond the first 50 or the check-text budget. Reviews and summaries combine carried and displayed omissions in one line. Fresh and cached records share the 64 KiB guard.

## 0.213.11 — 2026-11-19

fix(pair): allow a separate wait budget for Visual QA

#### What

Add `qa_wait_seconds` (default 1800, range 60–7200) to shared Pair configuration and merge-plan output. Check and land waiters accept `--qa-timeout` for a lone unfinished required Visual QA check. Skills carry the remaining budget across pieces and use it for shadow QA waits.

#### Why

Healthy armed UI pull requests can need more than the existing 600-second CI budget for independent Visual QA. CI discovery and other checks keep that budget; existing stopping outcomes and auto-merge policy stay intact.

#### Checks

Fake GitHub and an injected polling clock reproduce expiry at 600 seconds and show completion after 900 seconds with the separate budget. Configuration, merge planning and waiter tests cover compatibility and stopping outcomes. The live UI run remains a coordinator check after installation.

## 0.213.10 — 2026-11-18

### fix(visual): hold classified non-UI heads until Pair succeeds

#### What changed

Visual QA now holds both UI and non-UI heads after classification when watch
passes `--await-pair-review`. The existing hold persists across watch restarts
and releases when every current-head Pair review check succeeds.

#### Why

Non-UI heads repeatedly launched Visual QA while Pair review was pending or
unsuccessful, producing held results and coordinator wakeups without useful work.

## 0.213.9 — 2026-11-18

### fix(visual-qa): keep clean passes for unchanged replay inputs

#### What changed

Foreman offers prior passed rounds from the same PR and merge-base. Pair reuses a clean pass only when the declaration apart from the head commit and all retained screenshot pixels and measurement values match. Reused rounds retain the current head's identity and evidence and identify their source. Older helpers get one retry without candidates.

Browser replays fix Date at 2026-01-01T12:00:00.000Z before navigation, keeping timers running. Missing clock support refuses replay.

#### Why

An assessor can judge identical evidence differently on a later head. Reusing an eligible pass avoids spending a lane attempt on that changed reading. A fixed browser clock also stabilizes time-dependent head and merge-base evidence.

#### Decisions

Keep exact pixel comparisons, existing merge-base classification and attempt accounting. Product server times and live data require product fixture pinning; live confirmation belongs to the coordinator after Pair deployment.

## 0.213.8 — 2026-11-17

### fix(pair): replay shared screenshot pushes after a lost race

#### What changed

The API push helper accepts `--shared-branch` to replay disjoint commits on a moved shared tip, with at most three replays. It refuses overlapping paths, dirty worktrees, Git mode and leases, and synchronizes the clean pictures worktree to the returned head. The implement skill uses this flag for API-mode author screenshots and keeps plain pushes in Git mode. A fetched shared tip may advance beyond the published head; the helper verifies its ancestry and keeps the reported and local head pinned to its own publication.

#### Why

Concurrent UI lanes publish independent screenshot directories to `pr-pictures`. A lost ref-update race previously stopped a lane even when its files did not overlap the other lane's changes.

#### Decisions

Shared publication is opt-in. Ordinary PR pushes retain their fast-forward and lease behavior. Each replay overlays the original commit's changes from the common base onto the new tip, including files discarded by a later merge. Trees are checked locally, and every shared ref update remains non-forced.

## 0.213.7 — 2026-11-17

### fix(github): retain and attribute budget spend under contention

#### What changed

Budget records that cannot take the shared lock or complete a write enter a private pending log. Recording drains that log with replay deduplication and admission reconciliation; status includes pending calls without writing. Optional version-1 spend rows attribute charged work to a repository and command, separately from request counts.

Unauthenticated core observations appear under their own credential and cannot defer operator or App reads, including when a legacy ledger already contains a 60-limit observation.

#### Why

Contended writers dropped telemetry and left reservations unsettled, hiding the busiest callers. Unauthenticated responses could also falsely exhaust the operator's recorded budget.

## 0.213.6 — 2026-11-17

### fix(pair): bound GitHub requests while lanes wait

#### What changed

Landing, pending-QA merge planning and CI discovery share a GraphQL poll with adaptive 10-to-30-second intervals. Quiet polls make one request, slow evidence refreshes on observed changes, and repositories without a QA role skip QA reads. Review waits retry unpublished check updates at most every 30 seconds per process.

#### Why

Concurrent lanes share a GitHub App budget. Re-reading unchanged landing evidence every ten seconds drained that budget while PRs waited to merge.

#### Decisions

Preserve landing outcomes, exit codes, JSON fields and merge authority. Add `merge-plan --wait-qa` and `wait-checks` to enforce neighbouring wait intervals. Keep all reuse in memory within one command.

## 0.213.5 — 2026-11-17

### fix(github): reuse coordinator config and retain pinned file bodies once

#### What changed

Coordinator processes conditionally revalidate the default-branch config, reusing its body on 304. Commit-pinned Contents reads retain one body without a second ETag copy.

#### Why

Repeated config downloads spent core requests on every command. Duplicate pinned bodies consumed the shared evidence store's retention bound and could evict reusable files.

#### Decisions

Keep the existing access partitions, freshness and retention limits. Bootstrap shares live access validation with its snapshot acquisition. Blob evidence from #1177 continues to own declaration and reference reuse. Fresh raw config readers retain their existing behavior.

## 0.213.4 — 2026-11-17

### fix(visual): reuse blob evidence and read QA inputs from checkouts

#### What changed

Snapshots retain scenario declaration text and derived reference metadata in private, bounded local storage keyed by repository and Git blob identity. QA readers use exact Git object bytes for commits available in their checkout.

#### Why

Unchanged scenario files were downloaded on every fresh snapshot and QA run, exhausting the shared GitHub installation budget.

#### Decisions

Live pinned tree reads establish blob identities before reuse under either read policy. Failed or truncated reads are not retained. Current scenario evidence is protected from retention eviction; commit-and-path tracker reuse retains its existing policy.

### fix(visual): authenticate QA with a dedicated model token

#### What changed

QA assessment and reference coverage use a QA-owned mode-600 subscription-token file and refuse before starting Claude when it is unavailable or unsafe. Backend failures expose fixed, credential-free causes through Foreman's coverage result. Setup documents provisioning, renewal and restart behavior.

#### Why

The QA account has no desktop login, so a restart left its login keychain locked and model requests opened password prompts while hiding the cause.

#### Decisions

Use the established CLAUDE_CODE_OAUTH_TOKEN environment route, with no user settings or keychain fallback. The coordinator verifies the locked-keychain live request after merge.

## 0.213.3 — 2026-11-17

### fix(visual): bound QA retries after unaffected runs and helper failures

#### What changed

Default-branch QA settles an existing attempt as passed when the commit has no affected scenarios. Commits without a record still return unaffected without creating one. PR coverage-helper failures use the existing exponential backoff and six-attempt limit, even when gate fingerprints are missing or change.

#### Why

A transient default QA hold survived later unaffected runs, relaunching on every watch poll without spending another attempt. PR helper failures could also relaunch on fingerprint changes, exhausting the shared GitHub budget.

## 0.213.2 — 2026-11-17

### fix(github): reserve shared capacity for automated coordinator reads

#### What changed

Coordinator reads carry a global `--automated-read <owner/repo>` origin marker, select the existing owner App where permitted, and reserve shared credential and bucket capacity before transport attempts. Budget deferrals include a structured UTC eligibility time and remain deferrals through command and optional-evidence handling. Coordinator guidance and its scenario keep local child supervision active while heavy reads wait for recovery.

#### Why

Automated coordinator CLI processes previously retained the foreground operator exemption, allowing concurrent reads to consume capacity reserved for founder operations.

#### Decisions

Keep origin, credential, authority and evidence freshness independent. Retain version-1 budget observations and store admission reservations separately under the same short lock. Bound REST pagination per page and GraphQL connection work per attempt; retain uncertain spending until reset. Coordination covers participating processes sharing one OS account and state root.

## 0.213.1 — 2026-11-17

### fix(github): share coordinator read evidence across CLI processes

#### What changed

Observational coordinator commands validate their mutable GitHub envelope live and reuse a complete private hydrated generation for at most 60 seconds. Successful commit-pinned file, directory, comparison and workflow evidence is shared across processes with per-key claims, private atomic files and bounded retention. Conditional required-check reads retain their effective identity.

Authority and action entry points explicitly establish fresh read policy, including when invoked from an advisory context. Existing signatures and command JSON remain unchanged.

#### Why

Separate CLI processes previously repeated full hydration and charged immutable downloads during each coordinator wake, exhausting a shared credential budget.

#### Decisions

Use the issue's file-backed adapter design and coordinator Decision D1's entry-boundary enforcement. Partition by validated host, repository, principal and scope; token rotation does not key App evidence. Unresolved scope disables reuse. Keep live validation cost visible; this change does not eliminate mutable requests or claim production budget measurements.

## 0.213.0 — 2026-11-16

### feat(visual): wait for Pair approval before UI QA

#### What changed

Watch holds UI heads with `waiting for Pair review` until every current-head Pair review check succeeds. Approval releases the hold on the next poll, including after a watch restart. Non-UI, unknown, acceptance-only and default-branch QA retain their existing behavior.

#### Why

Replaying heads during code review wastes QA runner capacity and assessment spend when review fixes replace those heads.

#### Decisions

Watch passes `--await-pair-review` to the runner using its existing check inputs. The runner applies the hold after classification and before gate preview or replay work. Each hold spends one attempt and only Pair success releases it.

## 0.212.0 — 2026-11-16

### feat(design): let design lanes update existing Visual QA checks

#### What changed

Design issues include existing scenario declarations for policy recipes in their lane touches. Design lanes update selectors that their markup would break to match both current and designed markup, and re-pin affected declarations in the acceptance-only PR.

The design note names changed checks and re-pinned declarations and tells the implementing lane to leave acceptance inputs unedited.

Already self-pinned declarations reorder existing recipe keys so their pin advances with the design merge, without changing their parsed values.

#### Why

Implementation PRs cannot mix application code with acceptance inputs. Updating checks and pins with the design keeps current screens certifiable and avoids a separate acceptance repair issue before implementation.

### fix(visual): preview delegated acceptance and silence schema warnings

#### What changed

Acceptance-only Visual QA dry runs preview success under a covering grant when Pair review has succeeded, naming the grant, revision and decision issue without writing or publishing. Other helper conclusions and uncovered acceptance retain their outcomes.

The visual attestation schema explicitly types the three conditional obligations arrays, removing strict type warnings without changing valid documents.

#### Why

A dry run discarded a resolved delegation and incorrectly requested a founder bypass that the live run did not need. Shared schema compilation also polluted Visual QA command diagnostics with three warnings.

## 0.211.7 — 2026-11-16

### fix(pair): arm auto-merge while required Visual QA is pending

#### What changed

Pair can arm an approved head while its required Visual QA check is missing or pending, and keeps an already armed PR armed. Shadow QA still holds arming or disarms. Failed and cancelled QA checks retain their blocking behavior.

#### Why

GitHub already holds an armed PR until required checks pass. Waiting to arm could leave approved PRs unarmed after the lane exhausted its QA wait.

## 0.211.6 — 2026-11-16

### fix(lanes): exempt transient transport exits from attempt budgets

#### What changed

Record network and transient GitHub publication failures as uncharged exits within the existing shared limit of five model host or transport failures. Resume evidence and lane output distinguish their kinds and select transport recovery before repeated causes.

#### Why

A failed Pair publication could consume the automatic attempt budget even after the lane completed its work and passed checks. Evidence now comes from the last push command in the transcript, or terminal harness errors without a valid result; ordinary lane failures stay charged.

## 0.211.5 — 2026-11-16

### fix(visual): suppress review-only QA retries while Pair is pending

#### What changed

Visual QA holds with the Pair pending reason ignore review-set changes while the Pair review check is absent or pending. Pair check transitions and new heads still retry. After Pair review completes, these holds retain fingerprint-driven retries so later QA publication can resolve them.

#### Why

Review updates during an unfinished Pair review repeatedly launched QA runs that returned the same pending hold, consuming QA slots and GitHub requests.

#### Decisions

Follow issue #1156 decision D1: restrict suppression to unfinished Pair review and preserve acceptance-only retry behavior, existing limits and serialized formats. Reuse the in-memory Pair state tracking, including its restart baseline.

## 0.211.4 — 2026-11-16

### fix(refine): report design-needed alongside other open questions

#### What changed

`foreman refine --apply` and its dry run report the `design-needed` or `design-needed-existing` gap for every `Design needed:` line, even when the draft also has other open questions. Those questions keep the ordinary open-question refusal next to it, and nothing is written. The drafting brief tells the drafter not to add a separate scenario-coverage question for an element it already marks `Design needed:`.

#### Why

During #1133, the drafter for a pilot repository issue marked the gallery modal `Design needed:` and also raised a founder call about scenario coverage for the same modal. Apply refused with only the generic open-questions finding, so a coordinator would have parked the issue as a founder decision instead of filing its design.

#### Decisions

Report the design gap in addition to the open-questions finding, not instead of it, so the refusal still happens before any write.

## 0.211.3 — 2026-11-16

### fix(lanes): authenticate Claude-harness lanes with a lane subscription token

#### What changed

The lane boundary passes `CLAUDE_CODE_OAUTH_TOKEN` from the lane's mode-600 `model-env.json` to Claude-harness lanes on the primary route. Codex lanes and OpenRouter routes never receive it. Doctor's new `lane-claude-auth` check runs `claude auth status` as the lane user when the implementer or designer harness is Claude, and reports a missing login with the `claude setup-token` fix. A lane that ends with the Claude host's `Not logged in` error is recorded as host failure kind `not_logged_in` instead of a charged attempt.

#### Why

The lane account has no GUI session, so it has no keychain and `claude auth login` cannot save a login. Since #789 the boundary passed no Claude token, so the first Fable design lane exited at once and used up an attempt.

#### Decisions

The lane mints its own token with `claude setup-token`, separate from the broker-held reviewer credential. Doctor checks only that a credential is present, not that it is valid. `not_logged_in` neither marks a route nor continues a PR.

## 0.211.2 — 2026-11-15

### fix(doctor): load lane token probe asynchronously

#### What changed

Doctor loads the lane token scope probe with dynamic import and reports whether an unavailable probe failed at the broker token request, module load or repository read.

#### Why

The probe used require on an ESM graph with top-level await, so it could never verify lane token scope. Its discarded error obscured the cause.

## 0.211.1 — 2026-11-15

### fix(visual): stop relaunching passed QA with unchanged gate inputs

#### What changed

Watch accepts a passed local QA row for the same head and gate-input fingerprint even when its poll omits the QA App check. A completed non-success check from the configured QA App still prevents success. Status uses the same success rule.

#### Why

An open, unarmed PR could spend all six attempts repeating a passed no-visual-scope run while its head, Pair check and reviews stayed unchanged. Matching recorded success now stops those redundant launches and attempt-limit holds. Changed gate inputs still trigger QA under the existing retry rules.

## 0.211.0 — 2026-11-15

### feat(pair): recognise vertically shifted pre-existing visual findings

#### What changed

Visual QA checks unchanged finding regions at the head coordinates and then at vertical offsets up to 64 pixels in either direction in the same named, same-sized merge-base capture. Fresh assessment and stored validation use the same rule.

#### Why

Adding or removing content above existing design debt can move it without changing its pixels. Those findings remain warnings while changed content still fails the gate.

#### Decisions

Keep exact decoded pixel equality and the same x coordinate. A zero-offset match wins; otherwise require exactly one matching offset and keep ambiguous matches failing. Keep evidence ids and head regions unchanged without storing offsets.

## 0.210.2 — 2026-11-15

### fix(refine): preserve distinct decisions and skip nested copies

#### What changed

Refine apply filters decisions nested in draft Choices made alongside explicit Decisions entries, preserving each new decision once and reporting skipped copies in both dry-run and live output. Repeated new draft entries are collapsed only when their heading text is identical; distinct new headings with overlapping or missing titles are preserved.

Decisions without a `D<n>` author token compare normalized titles as word subsequences, so distinct same-date, same-author decisions are written while shortened copies remain duplicates. Identified decisions retain their existing identity rule.

#### Why

Copied nested decisions could be duplicated in issue bodies, while a different decision from the same date and author could be silently dropped.

#### Decisions

Follow the coordinator’s D1 word-subsequence rule: lowercase titles, collapse whitespace and strip trailing punctuation. A missing title matches, and a new summary contained as an ordered word subsequence of an existing one is treated as a copy and reported as skipped.

## 0.210.1 — 2026-11-15

### fix(pair): match merge-base findings with supporting captures

#### What changed

Visual QA now matches findings citing exactly one full-viewport screenshot against the merge-base even when they also cite supporting captures. Stored validation accepts the same evidence shape.

#### Why

Counting supporting captures as viewport screenshots prevented unchanged findings from being reported as pre-existing. The comparison still requires pixel-identical regions and excludes findings citing multiple viewports or no viewport.

## 0.210.0 — 2026-11-14

### feat(refine): detect missing designs before readiness

#### What changed

Design-configured refinement carries the design policy and detects drafter markers for new UI states. Apply refuses with a filing command or a founder call when design evidence already exists or is unavailable. The coordinator previews and files new design issues, and product refinement waits until its own design blocker closes.

#### Why

New rendered states need references before an implementer lane starts. Trusted scenario declarations and recipe checks inform the drafter; deterministic refusals and planner exclusion enforce the result.

## 0.209.0 — 2026-11-14

### feat(design): reserve design PR approval for the founder

#### What changed

Design issues withhold delegated acceptance and skip rearming, even when a live acceptance-change grant covers them. Status and handover list open design PRs after Pair approves the current head, identifying the product issue they unblock.

#### Why

Approving a new reference design is a product decision for the founder. Existing grants for acceptance upkeep must not approve designs automatically, and ready designs need to be visible to the founder.

#### Decisions

Recognise the validated design marker without requiring type or labels, so missing metadata retains the founder gate. Filter handover design rows by the product’s effective goal. Merged-lane verification retains its existing path.

### feat(refine): require product design scenario declarations

#### What changed

Refinement briefs list a product issue's trusted design scenarios, recipe references and expected design note. Apply and dry runs refuse omitted design scenarios with `visual-design-undeclared`. Launch and resume prompts point implementing lanes to the design directory.

#### Why

A merged design must become acceptance input for its product issue even when its recipe checks are absent from the UI path mapping.

#### Decisions

One pure helper derives the design inputs from the existing snapshot. It skips errored entries, matches the exact product number prefix, lists every matching directory's scenarios and uses the first directory by name for the expected note path. No extra GitHub reads or persisted fields are added.

## 0.208.0 — 2026-11-14

### feat(lanes): launch design issues with the designer skill and role

#### What changed

Ready design issues launch with the configured design skill and Pair designer model and effort, using only primary capacity. Their prompt names the product and its tracked design inputs. Plan and state mark design items and retain the shared parallelism limit.

Launch records each lane's skill alongside its model and effort. Resume retains these settings and rebuilds the design context; older records without a skill remain readable and use the implementer skill.

#### Why

Design work needs the founder-selected designer settings and must wait for capacity rather than use an implementer fallback.

#### Decisions

Capacity holds apply per role, while route exhaustion marks remain shared. Launch includes the same optional product design marker as plan and state so its human output can identify the designer independently of custom skill names. Existing lifecycle, queue, notify and supervision mechanisms continue to use the same ledger record.

## 0.207.0 — 2026-11-14

### feat(design): file design issues with recoverable product blockers

#### What changed

Added `foreman design` to report configured design work and default-branch scenarios. `--file` creates a ready design issue from a fixed template and adds its native blocker relation, with dry runs, read-back and recovery after interrupted writes. Refinement refreshes design lanes without drafting them.

#### Why

Design work needs its own issue and lane while the product issue remains blocked. One idempotent App command keeps filing and recovery consistent.

#### Decisions

The report always exits successfully with eligibility reasons. Filing refuses ineligible products, reconciles existing designs before creating, and reuses the directory recorded on earlier designs across product retitles. Only open Task issues carrying `spec: ready` can be adopted as existing designs; other marker matches are reported as untrusted and do not prevent filing a fresh design.

## 0.206.0 — 2026-11-14

### feat(visual): defer design scenario QA for open product issues

#### What changed

Default-branch Visual QA defers newly certifiable design scenarios while their local product issue is open. Deferrals name the scenario and issue in the commit log and in the result reason when every candidate is deferred. Existing held attempts finish successfully with no scenarios so watch stops retrying them.

#### Why

Designs describe planned UI. Assessing them before implementation sends findings about work that is already planned. Closed or missing product issues keep normal assessment, and implementing merges retain the existing parent-certification behavior.

## 0.205.0 — 2026-11-14

### feat(pair): add design skill and pinned mockup renderer

#### What changed

Pair ships a design skill to both hosts and a standalone `qa-mockup.mjs` renderer. Design lanes produce self-contained HTML, rendered references, self-pinned scenarios, recipe checks and a handoff note in an acceptance-only PR for the founder.

#### Why

New UI states need a reviewed design reference before implementation. Pinned rendering, font reporting and refusal of network requests or page errors prevent unusable mockups from becoming references.

#### Decisions

Reuse the existing distribution path and copy the small replay profile/Playwright handling without changing replay. Keep design approval with the founder and exercise renderer refusals with a separate synthetic Playwright module.

## 0.204.0 — 2026-11-14

### feat(visual): resolve self-pinned recipe revisions

#### What changed

Scenarios may use `recipe.revision: "declaration"`. Acceptance-only PRs check the recipe at their head; trusted replay resolves the declaration's last change at the pinned default-branch commit before validation and identity calculation. Pair refuses replay when the self-pin has not been resolved.

#### Why

A squash commit cannot be named before merge. This lets one acceptance-only PR add a check and its scenario without a second PR to pin the merged recipe.

#### Decisions

History reads are aliased and chunked through the existing GitHub transport. A declaration edit re-pins the recipe; unrelated default-branch commits do not. Default-branch validation uses historical resolution so its review identity matches replay.

### feat(design): declare design policy and designer role configuration

#### What changed

Added optional repository design policy, a product reference in design issue blocks,
and three lint rules for Visual QA configuration and native product dependencies.
Pair resolves independent designer settings across its configuration layers, with
fable at medium as a joint default. Config explanation reports the role's sources;
doctor verifies the named design skill inside the lane account's installed plugin.

#### Why

Design lanes need shared vocabulary before filing and launch routing are added.

#### Decisions

Keep contract version 2 by preserving existing lint acceptance of arbitrary Pair
keys. Designer values are validated when that role is resolved, independently of
the implementer. Design artifacts live under the Visual QA scenario directory.

## 0.203.0 — 2026-11-14

### feat(github): reuse broker tokens and conditionally read snapshot files

#### What changed

The broker caches ready lane and QA installation tokens privately until ten minutes before expiry. Reviewer tokens still mint per request. Doctor probes the cache directory for lane access.

Snapshot file, ruleset and branch-protection REST reads send stored ETags and reuse cached bodies on 304, retaining existing App and operator routing. The process cache holds at most 200 entries and 32 MiB of bodies.

#### Why

Repeated wrapper requests and unchanged snapshots were spending GitHub budget on new tokens, readiness reads and unchanged files. Cache hits avoid those costs while keeping repository and permission scopes.

#### Decisions

Token files use atomic private writes after readiness and best-effort fallback to minting. Concurrent misses may both mint. ETag entries stay in memory and key on path with query; files pinned to a new main SHA miss. Live budget comparison remains a coordinator check after merge.

## 0.202.0 — 2026-11-14

### feat(github): use App tokens for unattended reads

#### What changed

Watch and standalone Visual QA and PR-check runners read GitHub with the Foreman App installation token. Reads and writes share the in-process token cache and installation budget identity. Interactive commands and operator-only operations retain the login, including classic branch protection.

#### Why

Background polling should spend the installation's shared budget instead of the founder's personal budget.

#### Decisions

Read identity is an explicit, inherited context. Missing App configuration or an owner installation falls back with one notice per reason and owner. Configuration, mint and permission errors fail visibly. Tokens stay in each GitHub child's environment. Installation budgets are shared by repositories under the same owner and App.

## 0.201.0 — 2026-11-14

### feat(budget): defer background work before GitHub budgets run out

#### What changed

Watch postpones eligible Visual QA, PR-check and snapshot launches until the shared credential budget resets, using the optional `budget.github_defer_percent` threshold (default 20). Deferred snapshots remain pending through quiet polls and retain the last snapshot-derived state until refreshed. Queued processing continues to receive fresh snapshots. Deferrals log once without spending attempts or interrupting children.

`decide` refuses before its first write when recorded operator or Foreman App core budgets cannot cover its remaining body and verification steps, including gate-only retries. Unknown or unreadable budgets permit work.

#### Why

Preserve GitHub capacity for founder commands and avoid predictable partial decision writes when a credential is nearly exhausted.

#### Decisions

Keep deferral at watch launch points and preserve QA cooldowns. Use stderr diagnostics without changing ledger or event formats. Retain the contract version because the configuration key is optional. The decision guard uses recorded header-bearing operations only and does not reserve capacity.

## 0.200.1 — 2026-11-14

### fix(visual): defer rate-limited QA retries and skip no-scope snapshots

#### What changed

Visual QA records GitHub reset times as optional ledger retry deadlines. Watch waits for those deadlines before relaunching failed publication attempts, with bounded exponential backoff when no future reset is available.

No-scope PR classification uses a bounded GraphQL scope read and the trusted policy instead of a full snapshot. Ambiguous, truncated, visual or acceptance-changing inputs retain the full path.

#### Why

Repeated rate-limited attempts amplified GitHub API exhaustion. Full snapshots also spent the founder credential budget on PRs without visual scope.

#### Decisions

Keep older ledger rows valid and preserve non-rate-limit retry behavior, review holds and the attempt cap. Keep retry deadlines internal when projecting `lanes --json`, preserving its published schema. A missing target falls back to snapshot classification so missing PRs retain the existing refusal. Build shortcut attestations with the existing attestation builder so their identity and publication behavior match full no-scope classification.

## 0.200.0 — 2026-11-14

### feat(github): track shared GitHub budgets and component usage

#### What changed

Transport calls record credential, component and rate-limit observations in a machine-wide budget file. Status reports the observed remaining budget, reset time and calls over the preceding hour in human and JSON output.

#### Why

Coordinators for several repositories share GitHub credentials. Shared measurements show which work consumes their budget and provide the evidence for later deferral and write guards.

#### Decisions

Capture response headers without extra sampling calls. Preserve filtered and paginated gh output and record counts when headers are unavailable. Storage failures log a diagnostic while preserving the request result. Deferral and write guards remain in #1117.

## 0.199.1 — 2026-11-13

### fix(upgrade): scope the Codex Pair listing to the local marketplace

#### What changed

`install-distribution` (and so `foreman upgrade`) and doctor's `lane-pair` check list the Codex Pair plugin with `codex plugin list --marketplace vulcancode-local --json`.

#### Why

An unscoped `codex plugin list --json` also requests Codex's remote plugin catalog. Through the lane boundary that request took about 60 seconds, the boundary killed the call after 30 seconds, and the upgrade's lane Codex host was refused at `plugin-list` on every retry.

#### Decisions

Doctor's founder `codex-plugin` check and `foreman routes` still list every marketplace, because they check an arbitrary configured plugin rather than Pair.

## 0.199.0 — 2026-11-13

### feat(upgrade): show structured progress and a clear verdict

#### What changed

Upgrade prints each step once on stderr, with coloured status markers, bold titles and indented host, account and helper results. The final verdict names the target or failed-step count, followed by command remedies on separate lines and the session restart notice. Dry runs use the same layout; NO_COLOR always disables colour.

#### Why

Duplicated progress and a dense closing summary buried failures and their remedies. JSON stdout and exit codes keep their existing shape and meaning, including across the phase-two child boundary.

#### Decisions

Keep display fields out of serialized steps. Carry failed child command remedies in a separate results-file map, which older parents ignore; accept older children without that map.

## 0.198.3 — 2026-11-13

### fix(upgrade): retry recoverable lane Pair host failures

#### What changed

Upgrade retries recoverable lane host failures across five installer runs, waiting 5, 10, 20 and 30 seconds. Listing refusals retain a bounded, redacted stderr tail and display it behind a fixed `stderr|` prefix in the Pair hosts detail so lane output cannot imitate Foreman remedy lines. Failed upgrades direct the operator to `foreman upgrade`, naming any missing lane CLI prerequisite.

#### Why

Transient lane listings could outlast the installer's per-call retries and leave the operator with manual installer commands. A longer retry window lets upgrade finish on its own while retaining the diagnostics needed to investigate persistent failures.

#### Decisions

Keep per-call retries and per-host rollback. Retry only readable reports whose broken rows are recoverable lane hosts; preserve founder behaviour and the installer's low-level manual fallback.

## 0.198.2 — 2026-11-12

### fix(upgrade): show phase-two progress as each step runs

#### What changed

Phase two prints each step's title before starting it and its detail and remedy when it finishes, including skipped steps. Root blocks appear after their step's title. Both the newly installed CLI and in-process path emit results once on stderr, preserving JSON stdout and the final summary. An unexpected phase-two failure prints a phase-wide error and remedy without replaying step progress.

#### Why

Slow phase-two steps previously left the terminal silent until the entire phase finished, making a working upgrade look hung and hiding which step was running.

## 0.198.1 — 2026-11-12

### fix(upgrade): detect and recover stale lane Pair hosts

#### What changed

Retry lane host listings independently and continue switching the healthy host when another refuses. Missing lane CLIs or registrations fail the host step. Verify installed lane Pair files against the target receipt, including hosts already registered at the target release. Upgrade reports every stale lane host with its reason and a plan command that preserves its known marketplace root.

#### Why

An upgrade could report success while leaving both lane hosts on the previous release, and the Codex fallback could fail against an existing marketplace.

#### Decisions

Reuse doctor’s digest probe and content comparison without changing doctor behavior or the report format. Listing retries belong to each host, with three attempts and injected two-second waits; remove the whole-run upgrade retry. Keep rollback independent for each host. Allow verified same-release reinstall plans so a stale cache can be repaired even when its registration already names the target; retain receipt verification and checkout refusals.

## 0.198.0 — 2026-11-12

### feat(visual): name default-branch QA findings in founder alerts

#### What changed

The founder QA helper reads bounded verified findings for finished runs without a PR. Default-branch QA stores those summaries and watch includes up to eight findings per event. Founder alerts identify findings or explicitly report unavailable text. The alert command accepts UTF-8 message files so model-written text stays out of shell command text, and the event grader includes the Telegram prefix in its message budget.

#### Why

Default-branch findings previously required opening the private QA report before the founder could identify follow-up work. Unavailable helper reads now retain the existing verdict and alert context.

#### Decisions

The read stays on the founder channel and validates stored reports without publishing or calling a model. Text is scrubbed and bounded at both transport boundaries; old ledger rows remain supported. Enabling text requires a Pair release and trusted QA helper redeployment.

## 0.197.2 — 2026-11-12

### fix(body): respect nested Markdown code fences

#### What changed

Issue headings, unchecked Done when actions and refine intermittent evidence share the Choices parser's fence rule. Only a line containing the opening character repeated at least as many times closes a block; shorter markers, different markers and trailing text stay inside it.

#### Why

Nested examples could expose fake headings or actions, hide real content, or supply intermittent evidence found only in code. Longer closing fences now end those examples consistently.

## 0.197.1 — 2026-11-12

### fix(pair): tolerate delayed ref reads after API publication

#### What changed

The Pair push helper waits for the published head with up to five ref reads and
two-second pauses through its injected sleep. A persistent mismatch still fails
before moving local HEAD; ref-read errors still stop immediately.

#### Why

GitHub can briefly return the previous branch tip after a successful ref update.
Waiting through that lag lets publication synchronize local HEAD and its upstream
with the App-signed commits and preserve the tested tree.

### fix(refine): preserve intake markers when applying drafts

#### What changed

Refinement carries the live issue's intake markers through section replacements, keeping each distinct marker exactly once. Markers in untouched sections stay in place; drafts cannot add or replace them.

#### Why

Losing the marker prevented a retried intake from finding an already refined issue and could create duplicate work.

#### Decisions

Keep marker handling inside the body merge so writes, dry runs and lint share the same final body. Leave the intake marker format and candidate matching unchanged.

## 0.197.0 — 2026-11-12

### feat(refine): report optional scenarios without rendered elements

#### What changed

The refine brief keeps mandatory Visual scenarios and limits additional scenarios to captures showing a rendered element the issue changes. Drafters name that element in an indented continuation.

Apply reports optional declarations missing that element in a warnings array and human output, in live and dry runs, without changing readiness or refusing the draft.

#### Why

Unrelated optional captures can bring existing design debt into review of a narrow UI change. Required recipe selection is shared with the plan classifier so apply uses the same policy boundary.

## 0.196.0 — 2026-11-12

### feat(visual-qa): assess newly certifiable default-branch scenarios

#### What changed

Watch schedules a separate, commit-pinned Visual QA run when a merged commit first makes a scenario certifiable. Results persist independently of PR QA, and non-passed scenarios produce a deduplicated founder alert naming the commit, verdict and assessment run.

#### Why

Existing design debt should become visible when acceptance captures become certifiable, before unrelated UI work inherits the findings.

#### Decisions

Use the merged PR as the shared QA slot owner. Compare structural certification at the first parent and merged commit, with live reference coverage only for new candidates. Default-branch assessments publish no GitHub checks or reviews and do not affect health or release recovery. Deduplicate notifications by the finished ledger run so later attempts can add findings; include mechanical failure reasons even before any assessment. Busy slots wait for observed free capacity, automatic retry holds stay in-session, exhausted holds reach the founder, and live default runners block upgrade.

## 0.195.1 — 2026-11-12

### fix(visual-qa): delegate acceptance for Refs-linked PRs

#### What changed

Acceptance-only PRs without closing issues resolve their grant subject from line-level same-repository Refs links or a ledger-confirmed issue branch. Conflicting or absent subjects retain the founder bypass and explain the cause. Live attestation checks preserve the previewed head and closing list.

#### Why

Recipe and scenario PRs use Refs to keep the product issue open until implementation lands. A covering acceptance-change grant should authorize those acceptance-only PRs.

#### Decisions

Keep the closing-issue path first and do not override multiple closing issues. Confirm branch fallback against the read-only lane ledger; a single Refs link conflicting with it is ambiguous. Reuse the existing grant, decision marker and attestation format.

## 0.195.0 — 2026-11-12

### feat(visual-qa): report unchanged merge-base findings as pre-existing

#### What changed

Failed UI assessments replay their declared scenario at the PR merge-base. Verified finding regions that exactly match the same named, same-sized base screenshot remain visible as pre-existing warnings without failing Visual QA. New differences still fail.

Unavailable baseline evidence retains the original head result and records a bounded reason. Cleanup, interruption, lease and budget stops preserve their existing behavior; older stored reports and ledger rows still load.

#### Why

A narrow UI fix should not inherit failures for unchanged design debt already visible at its merge-base.

#### Decisions

Compare decoded pixels in code before computing verdicts. Base evidence shares the existing request caps and only includes full-viewport screenshots. Revalidate every stored exemption against retained provenance and pixels.

## 0.194.2 — 2026-11-12

### fix(pair): waive red commits for acceptance-only PRs

#### What changed

Pair merge-plan waives bug and feature red-commit requirements when a trusted current Foreman attestation classifies the head as unknown with an `acceptance_only:` reason. It reports `red commit waived:` when the waiver applies. QA status exposes the attestation fact as `acceptance_only`.

#### Why

Acceptance-only changes contain no executable code for a test-only red commit to precede. Requiring one blocked their merge workflow even when their declared visual evidence was available.

#### Decisions

Reuse the existing classification evaluation without another GitHub read or path classifier. Stale, missing and untrusted attestations retain the existing rule; approval, Screens and Visual QA gates still apply. The QA status schema includes the new boolean to keep emitted status valid.

## 0.194.1 — 2026-11-11

### fix(coordinator): keep Codex AFK supervision in the active turn

#### What changed

Codex AFK coordinators keep polling the watch reader within the active turn until the scoped goal completes, the founder stops them or a real blocker is reported. Event batches, empty polls and reattachment trigger fresh reconciliation. Hosts without continuation support refuse unattended startup before readiness or work begins.

#### Why

A healthy watch can record PR events after the coordinator ends its turn, leaving those events and owed work unattended until another founder message.

#### Decisions

Keep watch detection and AFK authority unchanged. Reuse the same attach arguments and the existing service offsets. Keep the synthetic host probe manual and outside the shared suite; accept read-only Git global options in its shim while preserving write refusals.

## 0.194.0 — 2026-11-11

### feat(pair): pass coverage-only screens with warnings

#### What changed

Visual QA approves screens whose rounds passed or are explicitly coverage-only. Uncovered acceptance detail ids and criteria appear as warnings in the review and successful required check. Findings, blocked rounds, other inconclusive results and legacy results keep blocking.

#### Why

Implement the founder's D2 ruling after declaration-time coverage checks landed, so UI PRs no longer inherit holds for declaration coverage gaps.

## 0.193.1 — 2026-11-11

### fix(visual): stop review-only retries of acceptance-only holds

#### What changed

Watch retains the Pair check state for each launched PR head. Finished acceptance-only holds ignore review-only fingerprint changes and retry on a new head or Pair check transition, preserving existing transient retries and limits.

#### Why

Repeated deterministic holds consumed QA slots without changing the result.

#### Decisions

Keep the baseline in memory and establish it without launching after a watch restart. Ledger and fingerprint formats stay unchanged; policy, helper and grant changes take effect through the existing triggers.

## 0.193.0 — 2026-11-11

### feat(visual): check scenario coverage before acceptance approval

#### What changed

Acceptance-only scenario declarations report non-certifying captures, invalid reference frames and acceptance details absent from their references before Pair approval. Defective heads cannot receive delegated acceptance approval. Reference visibility uses the founder-only coverage helper and a private per-head content cache; dry runs only read it.

#### Why

A declaration defect should be caught when its acceptance inputs change, before dependent UI PRs inherit impossible coverage obligations.

#### Decisions

Keep declaration coverage separate from UI scenario validation. The helper assesses only the reference and writes no durable QA report or ledger entry. Concurrent cold cache misses may both call the helper; failed answers are never cached.

## 0.192.0 — 2026-11-11

### feat(authority): apply per-action expiry limits and preview renewal reminders

#### What changed

Grant and update allow up to 365 days for implementation-choice, recovery-followup, retry-extension and acceptance-change. Other actions, including mixed grants, retain a 30-day limit. Store validation uses the same limits for active and revoked records.

Authority show exposes due reminders within seven days of expiry, with a revision-specific alert key, deterministic message and exact renewal preview. The coordinator sends them through the existing deduplicated alert path on each wake.

#### Why

Routine grants need fewer founder renewals while broader authority retains a short review window. Expiry reminders make renewals visible without renewing grants automatically.

## 0.191.0 — 2026-11-11

### feat(visual): delegate acceptance-only Visual QA through a scoped grant

#### What changed

Added the grantable `acceptance-change` authority action. On an acceptance-only PR covered by a live grant for its single closing issue, `foreman visual-gate` records the decision and its Authority line in the issue, publishes the attestation with a `{grant, revision, decision_id}` delegation, and the Pair QA gate concludes `success` once Pair review succeeds. Pair `qa-status` treats the matching current-head gate success as satisfied so the lane arms instead of handing back. Uncovered, mixed, degraded, unreplayable-pin and stale-head cases keep the existing failure, pending and `action_required` outcomes.

#### Why

Acceptance-only PRs, including recipe and scenario pairs, previously needed a founder ruleset bypass for every merge because `action_required` can never satisfy the required `Visual QA` check. The delegation lets the founder grant that acceptance once, while Pair review, the exact head and intact evidence remain mandatory.

#### Decisions

Followed issue #1070: the grant is evaluated only in `foreman visual-gate`, the Foreman App attestation carries the delegation, an older QA Pair copy fails closed on the unknown field, unreplayable `recipe.revision` pins are never delegated, and a rerun for the same head reuses the recorded decision.

## 0.190.0 — 2026-11-11

### feat(cli): upgrade Foreman, Pair and the trusted helpers in one guided command

#### What changed

Adds `foreman upgrade [--release <X.Y.Z>] [--dry-run] [--force] [--json]`. It refuses while any ledgers show running lanes or live runners, stops and restarts the running watch services, installs the global CLI, and re-executes the new CLI to upgrade packaged skills, host Pair plugins, the reviewer Pair copy and helper, the QA helpers and `diagnostic.json` `qa_replay.pair`. Root steps run through `sudo` after printing their block; `--dry-run` reports versions, targets and blocks without writing.

`install-distribution` now reports a lane listing refusal as `{stage, code, signal}` on the host report and human reason. `foreman upgrade` retries that refusal once and reports the stage with its remedy.

The reviewer copy block builder is extracted from doctor into `trustedCopyBlock`, which doctor and upgrade share; doctor's fix text is unchanged.

#### Why

The 0.188.1 upgrade needed several manual commands and a hand-written script aborted halfway, leaving both watch services stopped and the reviewer and QA copies stale. One command that refuses on active work, asks for sudo only for root steps and always restarts the watch services makes the upgrade repeatable and leaves a clear summary of failures and remedies.

#### Decisions

- Phase one keeps the old CLI alive to stop the watch services and restart them in a `finally`, so a failure never leaves one stopped.
- Phase two runs on the newly installed CLI through an internal environment variable and results file, because the old process has already loaded the old modules.
- `--dry-run` reads the registered distributions and helper targets but does not call install-distribution's preview.

## 0.189.0 — 2026-11-11

### fix(visual): name acceptance-only scenarios pinned to a dropped recipe revision

#### What changed

`foreman visual-attest` now reads each changed scenario under `scenario_dir` at the PR head. When a scenario pins `recipe.revision` to a revision that is not an ancestor of the default-branch SHA, or to a value that is not a full lowercase SHA, its `acceptance_only:` reason names the path and revision and says the revision is not on the default branch. Deleted, unreadable and unparseable scenarios keep the plain reason.

#### Why

A squash merge replaces PR-branch commits, so a scenario pinned to a branch commit cannot replay after merge. The hold is visible to the coordinator and founder before a bypass merge, instead of blocking the next Visual QA run.

#### Decisions

- The check runs in `attest`, not the pure `buildAttestation`, because the snapshot's visual evidence is read from the default branch and does not hold the PR's changed scenario text.
- The `acceptance_only:` prefix is unchanged so the QA gate summary shows the annotated reason without a Pair change. The classification stays `unknown` and the gate conclusion stays `action_required`; this is a hold annotation, not a new failure.

### feat(lanes): continue a lane after a session-bound provider rejection

#### What changed

A lane whose latest attempt ended on the closed provider message `No allowed providers are available` records host-failure kind `provider_rejected`. Watch, launch and resume classify it from the final Claude `result` event with `is_error: true`, from Codex terminal error events and from stderr.

The recorded failure is exempt from the charged automatic attempt budget and counts toward the five-failure host bound. `plan` and `state` admit a fresh session on the one open same-repository closing PR with reason `continues PR #N (provider rejection on attempt <a>)`, and the launch prompt names the provider rejection.

`launch` gains `--message <text>` for a continuation: the text appears in the prompt after the continuation block and is never persisted. A launch that does not continue a host-failure PR refuses with exit 2 without writing, as does a blank message. `resume` refuses a current-attempt `provider_rejected` with full evidence retained and directs the coordinator to a fresh plan and launch instead of reopening the poisoned session.

#### Why

A session-bound provider 400 fails every resumed request with the same error, so resume retries spent the attempt budget without a chance of success. Continuing in a fresh session on the existing PR branch reuses the existing usage-limit recovery path and lets the coordinator carry a correction.

## 0.188.1 — 2026-11-11

### fix(watch): restart a stopped watch service when a coordinator attaches

#### What changed

`foreman watch-service attach` now enables and starts an installed service that is stopped, using its recorded flags and checkout, waits for its heartbeat and tails its events. Its summary reports `restarted: true` for that case, distinct from a fresh installation. A service stopped while attach waits for its heartbeat still refuses `service-stopped`.

The coordinator skill and `docs/commands.md` describe the restart instead of leaving a stopped service down and notifying the founder.

#### Why

A coordinator that started against a stopped service refused to attach and left the repository without a watch, so no Visual QA or PR checks ran and no PR could merge until a founder restarted it. A watch that stays up now needs no founder step.

## 0.188.0 — 2026-11-11

### feat(pair): label every screenshot in the PR body and the Visual QA review

#### What changed

The Visual QA review puts a visible bold label line directly above every image, both in screen sections and in the folded block. Reference labels follow the scenario's reference kind: `approved_design` reads Approved design and `accepted_regression_baseline` reads Accepted baseline with the reference revision's first seven characters. Captures read This PR with the implementation's short SHA, the viewport, and the capture name when a round has more than one screenshot.

`merge-plan` defers or disarms a UI-attested PR when a counted `## Screens` image has no visible label line directly above it, naming the image. The implement skill, Pair READMEs and docs describe grouping `## Screens` by viewport with visible Before, After and optional Design labels.

#### Why

In #1851 the labels existed only as image alt text, which GitHub does not display, so readers could not tell the mockup from the web app or the base from the branch. The review also hard-coded Approved design for accepted regression baselines.

#### Decisions

Labels are bold lines followed by a blank line and the image, with the alt text repeating the same words without the markers. A label is the nearest non-blank line above a counted image and must contain visible text; the check does not parse its wording. Captures in the folded block append their evidence capture name only when the round has more than one screenshot.

### fix(visual): hold Visual QA when a UI PR has no closing issue

#### What changed

A pull request that changes a `visual_qa.ui_paths` area or `shared_paths` entry now gains an unclassified obligation when none of its readable closing issues declares a `Visual scenario:` whose recipe joins that area or entry. The obligation carries the area's or entry's first recipe and the reason `no_closing_issue` when the PR has no closing issue, or `no_declared_scenario` when its closing issues are unreadable or declare nothing for the area. Attestation therefore stays `unknown` and the required `Visual QA` check cannot pass on default recipes alone. Adding the closing keyword or the declared scenarios and pushing reclassifies the next run.

#### Why

Two probe PRs opened without a closing keyword and Visual QA passed each on the unrelated default `ui_paths` scenario, so the screens they changed were never captured. A gate that passes without seeing the changed area gives false assurance.

#### Decisions

The obligation comes from the PR's changed files, and the existing `reasons` field names the missing link without a new serialized field or gate code. The refine caller ignores the new declaration obligation because its own per-scenario gaps already report the missing declaration.

## 0.187.1 — 2026-11-11

### fix(ci): stop real-process tests timing out under full-suite load

#### What changed

Replay cleanup deadlines are an injected dependency (`cleanupTimeoutMs`, default
5 s) covering the recordings read and recipe cleanup stages, and the capture
driver's closing bound. The cleanup, interrupted-replay, verification-worker and
seeded-diagnostic tests now gate their deadlines on the operations and readiness
signals they wait for instead of wall-clock expiry. Readiness and release gates
in the fixture doctor and these tests poll their signal file rather than racing a
directory watcher.

#### Why

Every lane in the 2026-11-10 Visual QA batch saw the same real-process tests time
out or expire an operation budget during the full suite while each file passed
alone. A bounded run of two concurrent Pair suites plus the diagnostic file at
doubled load reproduced the interrupted-replay timeout in both suites on its
first run. The reproductions ended at `Operation budget expired: recordings
read`, `recipe cleanup` and `recipe doctor`, and at `diagnostic budget exhausted
during seed validation`; a hung process tree also showed the fixture doctor
waiting with its readiness file already written. Tests no longer depend on a
timer winning against a loaded machine, and no test was skipped, removed or given
a longer timeout.

#### Decisions

`cleanupTimeoutMs` is one dependency for both cleanup stages rather than a
separate knob per stage: they share the owner's cleanup path and the same
production default. The real replay child in the repair test is started through a
test fixture that supplies the owner's injected schedule, so the failure is
reproduced deterministically in a real process rather than by raising a bound.

## 0.187.0 — 2026-11-11

### feat(pair): scope a scenario's accepted difference to a region owned by another issue

#### What changed

An accepted difference may carry an optional `owner` of the form `#<n>`, naming an
issue in the scenario's own repository. Foreman keeps the entry while that issue is
open and removes it before validation and replay when the issue closes, reporting
`owner_closed@<pointer>`. Pair's schema accepts the field and refuses any other shape,
and the assessor records a departure it covers as a note naming the owner.

#### Why

A shared component being changed by another issue re-flagged on every QA round because
the scenario could not absorb it, and every absorbing edit needed a founder-bypassed
acceptance-only PR. The owner-scoped entry is recorded once and expires when its owner
closes, with no further file edit.

#### Decisions

Owner state comes from Foreman's snapshot, which holds open issues only, so Pair's
offline validator never reads GitHub. Validation still succeeds with a closed owner, so
the stale entry stops applying without demanding an acceptance-only PR. #988 is
unchanged: adding or removing an owner entry is still an edit under `scenario_dir` and
still marks the obligation `acceptance_changed`.

### feat(pair): make the Visual QA review terse, as in the approved review design

#### What changed

The published Visual QA review now leads with a plain summary line and one status
row per screen, and gives a section only to screens with validated findings or an
undecided criterion. A section holds the approved-design and PR image pair and one
numbered line per finding; unverified findings appear only as a per-screen count.
Notes, coverage reasoning, limitations, decision requests and full finding text
stay in the private report and the markers. The folded block keeps report and
video links, commit, scenario names, reference identities, reviewer model and
effort, captures of passed screens once, and the hidden markers. The review's
severity set is closed to `major` and `minor`; publication maps older or unknown
stored labels, and read-back still accepts them.

#### Why

The review design asked for a terse, image-led review, but reasons, notes and
decision requests had returned to the body. A review had grown to about 53,000
characters and 39 images, with validated findings buried among unverified notes.
The private report and markers already carry the long version.

#### Decisions

Stored results keep accepting any non-empty severity label so existing reports
still validate; only publication folds them into the closed set. Unknown labels
map to `major` so a label is never shown as a lesser severity. Rows and sections are per
screen (`screenVerdicts`), not per round, and a row carries no run or review id.

### fix(pair): repair the QA repair test assessor fixture

#### What changed

The synthetic assessor in `packages/pair/test/pair-qa-repair.test.mjs` now
returns `severity: "minor"` instead of `"cosmetic"` for its discrepancies.

#### Why

The assessor's model schema limits discrepancy severity to `major` or `minor`.
The fixture's out-of-set value made every assessment malformed, so the repair
loop refused to start and the file's tests failed. The fixture now matches the
schema; no production behaviour, assertion or test was changed to pass.

## 0.186.0 — 2026-11-10

### fix(pair): validate a discrepancy's actual region against full-viewport screenshots

#### What changed

A QA discrepancy's `actual_region` is now validated against the cited full-viewport screenshots only, and at least one full-viewport screenshot must be cited. A supporting region, scroll or click capture of different dimensions no longer invalidates a viewport-coordinate region. A discrepancy that cites only supporting captures fails `invalid_actual_region`.

#### Why

Rounds on pilot web fix PRs marked every real QA discrepancy `invalid_actual_region` because the region was required to fit a smaller supporting capture as well as the full viewport. Those rounds could not fail, merge, or reject noisy findings, and needed a founder admin bypass.

### feat(pair): refuse scenario acceptance details the replay evidence cannot decide

#### What changed

`qa-scenario.mjs validate` reports a new `unverifiable_detail` finding, one per acceptance detail that names a viewport width other than the declared one or depends on machine or environment state a replay cannot capture. Font details are accepted when they cite the `rendered-fonts` measurement. The scenario authoring docs state the rule with refused and accepted examples.

#### Why

Pilot visual QA rounds kept returning `inconclusive` because some declared acceptance details could never be decided by a single replay round, such as behaviour at other widths or a machine without a font installed. Refusing those declarations at validation time lets the author fix them before a QA run.

#### Decisions

Detection is deliberately narrow: explicit widths in the 320–7680 range and a short closed list of environment phrases. Width variants remain separate scenarios, so coverage across variants is unchanged. The validator reads only the declaration, so the `rendered-fonts` exemption is a citation check rather than a recipe lookup.

### fix(pair): repair the viewport rounds publication test fixtures

#### What changed

The `viewport rounds jointly cover a screen without changing their receipts`
test in `packages/pair/test/pair-qa-publish.test.mjs` now declares acceptance
details that name no viewport width, and its uncovered-detail expectations quote
the new text. Every case in the test and its assertions remain.

#### Why

The nine subtests failed in the `pair` job on `main` at `4e693fd`, turning the
aggregate `check` red. The test ran each width's scenario with a detail naming
all three widths, and the scenario validator refuses a detail naming a width
other than the scenario's own declared `viewport.width`. The validator is
correct; the fixture was stale.

## 0.185.0 — 2026-11-10

### fix(ci): report synthetic scenario setup failures with setup context

#### What changed

A command that fails to spawn or exceeds its timeout in `scripts/scenarios/sandbox.ts#checked` now throws an error naming the command, its arguments, the working directory, the timeout and elapsed milliseconds. The original spawn error remains the cause and keeps its code. `checked` accepts an optional trailing options object to shorten the timeout, which a seam test uses.

#### Why

The intermittent `spawnSync /usr/bin/git ETIMEDOUT` seen while validating #1024 arrived as a bare error with no command, directory or timeout, so it could not be told apart from a scenario behaviour failure. The stall's cause is unknown and moved to #1040; this change makes the next occurrence diagnosable.

#### Decisions

Follows issue #1031 decision D1: only the deterministic reporting narrows into this issue, while reliable setup waits for a labelled occurrence in #1040.

### feat(visual): carry recorded issue decisions into Visual QA accepted differences

#### What changed

Decisions recorded on a PR's linked issue now reach Visual QA as accepted
differences. Foreman reads the issue edit history, trusts a decision section
only when the Foreman App introduced it and the current body still contains
it, and appends it to the scenario's accepted differences before validation
and before replay. Each entry is `decision:<owner/repo>#<issue>:<D<n>>`
(or `C<n>` for a `## Choices made` bullet) with the decision text and a link
to its source.

The attestation `policy_digest` gains a `decisions` member, so adding or
changing a decision changes the attested `review_id` and the gate input
digest. The reviewer prompt records a departure covered by a `decision:`
accepted difference in notes rather than as a discrepancy.

#### Why

QA findings were asking implementers to undo choices already recorded on the
linked issue. The only route was an acceptance-only PR and a founder bypass.
Trusted issue decisions remove that detour while keeping issue text out of the
reviewer's authority: only the Foreman App's edit history, assembled in memory
by Foreman, supplies accepted differences.

#### Decisions

Trust is the Foreman App edit history (`userContentEdits` editor is the App's
`Bot` login and the section is unchanged in the current body). Unreadable or
over-one-page history, other editors, missing editors and an unresolved App
identity are treated as no decisions, which is today's behaviour. Decision
sets are capped at 32 entries and 16 KiB of reason text and dropped whole when
over.

## 0.184.4 — 2026-11-10

### fix(pair): remove remaining real deadlines from merged landing tests

#### What changed

Route the remaining merged-outcome landing tests through a deadline-free helper with a finite fake-GitHub read budget. Include reads already consumed when a fixture is reused, preserving its snapshot progression.

#### Why

A busy machine could exhaust the five-second landing deadline before reaching the scripted merged snapshot. Merged outcomes now depend on the scripted state, while deadline-driven and refusal cases retain their existing behavior and assertions.

#### Decisions

Keep production landing behavior, the already-fixed merged cases and the virtual-clock shadow-QA case unchanged. Retain the shortened-timeout regression seam and exercise empty-check recovery across open snapshots before merging.

### fix(pair): name the stage that expires a replay operation budget

#### What changed

A replay operation-budget expiry now records the stage that expired in its
`timed_out` diagnostic, for example `Operation budget expired: recipe doctor`.
The live-process cleanup test gives its doctor readiness poll a longer bound
through its own recipe copy so a loaded runner no longer expires it.

#### Why

Under the required Pair workload the cleanup replay occasionally timed out at
the five-second doctor bound. The generic `Operation budget expired` message
made a slow environmental stage indistinguishable from a process-cleanup
failure. The stage label identifies the expiring stage, and the test's own
bound removes the intermittent expiry without retries, tolerance or weaker
assertions.

## 0.184.3 — 2026-11-10

### fix(distribution): report progress while switching hosts

#### What changed

`install-distribution --apply --execute` reports download, verification, host switches, lane host checks and rollback to stderr as each phase starts, including with `--json`. Host phases distinguish the founder from the configured lane user. The final stdout report and exit statuses are unchanged.

#### Why

Long distribution upgrades appeared hung because the command printed its report only after all host work finished.

## 0.184.2 — 2026-11-10

### fix(supervision): respect external auto-merge disarms

#### What changed

Rearm and reconciliation refuse to arm PRs whose latest disable is external under the existing timeline classification, including during explicit environment recovery. CLEAN disarmed PRs still reach Founder notification judgement when a Re-arm notice was already delivered for the same attempt and head.

#### Why

The grace period and notice history must not override an external decision to leave a PR disarmed. Lane-owned manual disarms retain their existing rearm and notice behavior.

### fix(pair): show only the latest run per scenario in the Visual QA review

#### What changed

Visual QA reviews show one status row and comparison section for each scenario’s latest run on the current head. Screen-level uncovered criteria appear once, while round sections keep the detail id, coverage status and specific reason. Superseded reports, images, findings and receipt digests remain in the collapsed review data.

#### Why

Repeated runs and acceptance criteria made reviews difficult to read. The visible review now describes the same latest rounds as the existing screen verdicts, without changing verdicts, coverage rules or merge gates.

## 0.184.1 — 2026-11-09

### fix(pair): aggregate visual QA coverage across matching viewport rounds

#### What changed

Visual QA combines the latest current-head rounds with equal state and acceptance into one screen. A detail covered at one width can satisfy that screen, while failed or blocked rounds and other limitations still prevent approval. Reviews and gate reasons identify details no round covered; Foreman retains those reasons for status and cross-checks screen verdicts against its assessed rounds.

#### Why

Shared cross-width acceptance details left every individual viewport inconclusive even when the screen's combined evidence covered every detail. Round verdicts and receipt markers keep their original meaning, and older results without coverage-only classification remain conservative.

#### Decisions

Each reviewer judges its viewport's part of shared details. Pair records coverage-only status by limitation source and alone derives screen coverage; Foreman validates the published partition and verdict floors without reading private evidence. On relaunch it uses a read-only publication preview to retain rounds of passed screens, avoiding replay and model reassessment after a manual relaunch or changed review fingerprint.

Roll out Foreman and the host and lane Pair copies first with `install-distribution`, then update the founder-copied QA libexec Pair copy as documented in `docs/isolation.md`. Older Foreman refuses aggregated passes and older landing Pair treats their approvals as pending. Existing rounds remain per round until reassessed; the real #1834 prompt result requires its next coordinator-run QA evaluation.

## 0.184.0 — 2026-11-09

### feat(pair): capture rendered fonts as Visual QA evidence

#### What changed

Recipe measurements accept `property: "fonts"` to capture rendered font families and their web or system origin across up to 64 matching elements. Declared captures retain this evidence in the initial replay. Assessment accepts the font array and lets it support a full-viewport screenshot.

#### Why

Pixels alone cannot distinguish a bundled typeface from a locally installed copy. Capturing the browser's font usage gives the reviewer evidence for acceptance details about font origin and loading without an inspection session.

#### Decisions

Use Chromium's platform font usage rather than computed font stacks, de-duplicate entries and release the CDP session on success or failure. Keep screenshot coverage requirements unchanged. The synthetic suite does not establish font-origin reporting on the pinned real browser. Update Pair copies that capture or validate this measurement together because older schemas reject it.

## 0.183.6 — 2026-11-09

### fix(pair): retain and publish unverified QA discrepancies

#### What changed

Rejected reviewer discrepancies retain their text and citations with the first failed validation check. The HTML report and PR review show them as unverified findings. They cannot pass a round, cause a failed verdict, or enter repair markers.

#### Why

Validation previously dropped rejected findings and left only a generic limitation, hiding reported visual differences from people reading the review.

#### Decisions

The optional `unverified_discrepancies` result field preserves older results. Validation order and evidence ids stay unchanged. Update every Pair copy that validates or publishes results together (host, lane, reviewer and QA libexec): an older bundled schema rejects the new field.

## 0.183.5 — 2026-11-09

### fix(pair): make Visual QA reviews explain every round

#### What changed

Visual QA reviews identify each round by scenario, state, viewport, region names and run. Every round shows its outcome, coverage gaps, limitations, notes, decision request and labelled approved-design/capture pair. Repeated coverage gaps appear once. Reason text shortens with report links when publication budgets require it.

Image selection reserves one pair per round before deterministic extras under the 64-image cap. Empty historical image receipts are filled once; nonempty image sets, evidence and verification times are preserved. Screenshot evidence records an optional lowercase kebab-case region name from replay or inspection.

#### Why

Repeated scenario names, empty sections and hidden images made review outcomes hard to understand without opening private report data.

#### Decisions

Keep verdicts, coverage computation, merge gates and marker formats unchanged. Update every Pair copy that validates or publishes results together (host, lane, reviewer and QA libexec): older bundled schemas reject evidence carrying the new optional `region` field.

## 0.183.4 — 2026-11-09

### fix(pair): require author screens URLs that render in private repositories

#### What changed

Pair counts author Screens images only when they use a same-repository GitHub blob URL pinned to a full commit SHA with `?raw=true`. The implement skill and documentation specify that form and use the remote head returned by the pictures push.

#### Why

Raw GitHub image URLs do not use the reader's GitHub session, leaving private-repository PR screens inaccessible while the former gate accepted them.

#### Decisions

The gate checks URL form and repository identity without new GitHub calls. It counts at least one matching image, preserves the existing trusted UI classification and fence handling, and leaves file existence checks outside scope.

## 0.183.3 — 2026-11-09

### fix(visual): preserve attempts when QA runners are interrupted

#### What changed

Visual QA runners lost before reporting a result reuse their attempt slot for up to three relaunches per head. Watch and status name the interruption limit when it holds a head. Explicit retries spend a normal attempt after that limit; at attempt six the attempt limit takes precedence. The `lanes --json` schema accepts the optional interruption count exposed by ledger rows.

#### Why

Crashes and reboots should not exhaust a pull request's six QA attempts. A separate interruption cap bounds automatic recovery without charging infrastructure loss to the change. Older ledger rows remain readable with a default interruption count of zero.

## 0.183.2 — 2026-11-09

### fix(pair): preserve external auto-merge disarms

#### What changed

Pair merge planning refuses to re-arm after another actor disables auto-merge or GitHub reports a reason other than a manual disable. Foreman routes CLEAN externally disarmed PRs to Founder notification instead of a Re-arm notice. Late-conflict recovery notices tell the lane to rebase, push and leave its PR disarmed for the existing Founder notification route.

#### Why

An approved lane must respect a deliberate external disarm. Missing actor or enable evidence also refuses re-arming, while the lane's own manual disarm retains normal behavior.

#### Decisions

Compare the latest disable with the latest enable across merge, squash and rebase. Keep the decision in existing plan reasons and optional reconciliation evidence, without changing persisted watch data or the rearm command. A coordinator disarm remains external, with no re-arm exception.

## 0.183.1 — 2026-11-09

### fix(doctor): detect lane Pair content drift against release receipts

#### What changed

Doctor compares the configured implementer lane's installed Pair files with the matching registered distribution's release receipt after its existing version checks. It names changed or missing files and the matching release's lane-user install plan. Unavailable or malformed evidence reports unknown.

#### Why

Pair's component version can remain unchanged across releases, allowing an older lane plugin to pass the version check while running stale skills and helpers.

#### Decisions

Compare receipt-listed files only; ignore host-added extras. Probe digests read-only through the existing lane boundary. Resolve a drifted or unavailable distribution before comparing lane content.

## 0.183.0 — 2026-11-09

### fix(scenarios): capture final checker completion and report unfinished commands

#### What changed

Host probes observe the final output line even without a trailing newline. Host turns report command items that started or were in progress without a matching completion, and the checker assertion includes those unfinished commands in its failure diagnostic.

#### Why

A missing checker completion should identify the unfinished command, while a completed checker must remain observable regardless of newline termination. A final success claim still cannot substitute for a completed checker action.

#### Decisions

The synthetic event-order regression and the coordinator's earlier bounded investigation establish the capture guarantees. The cause of the original intermittent host omission remains unidentified; no retry, timeout change or relaxed completion assertion is introduced.

### feat(distribution): execute Pair host upgrades with rollback

#### What changed

`install-distribution --apply --execute` runs host install plans, rolls back failed hosts, reuses verified releases and reports final registrations for founder and lane users. It refuses active local work across repositories unless forced. Status reports Pair distribution drift with doctor's shared fix.

#### Why

Updating the CLI leaves Pair on the previous distribution. Executing the verified plans removes the repeated manual upgrade step and startup status exposes mismatches.

## 0.182.1 — 2026-11-09

### fix(doctor): report reviewer Pair copy content drift

#### What changed

Doctor compares the protected reviewer Pair copy's file digests with the registered Claude distribution and blocks readiness on drift or unavailable evidence. Status reports confirmed drift with the same founder refresh commands. Setup and command documentation describe refreshing after upgrades and retaining the prior helper and copy for rollback.

#### Why

A protected reviewer copy can silently run old code even when its Pair component version matches the installed release.

#### Decisions

Use content and path-set comparison, cap differing-file output at ten with a remaining count, and leave unknown status probes to doctor. Preserve the helper's environment and Node path when repointing it. Advance destination and helper backup suffixes together through `-refresh`, `-refresh-2`, and later refreshes when replacing the active versioned copy. Stop on other destination or backup collisions.

### fix(pair): make QA landing evidence tests deterministic

#### What changed

Run the approved, shadow and non-UI synthetic merged cases without a landing deadline. Bound fake GitHub snapshot reads independently of machine speed and retain the 1 ms timeout-unit seam.

#### Why

Subprocess startup under the package test workload could exhaust the five-second deadline before the scripted merged snapshot. QA evidence and external disarm assertions remain unchanged, as do production behavior and merge policy.

## 0.182.0 — 2026-11-08

### feat(pair): outline and number Visual QA findings

#### What changed

Failed screens show stacked marked designs and captures with red outlines and matching numbers. Passing, blocked and inconclusive screens keep captures in the collapsed review details. Baseline difference regions can tighten drawn outlines without changing recorded findings.

#### Why

Reviewers can locate each finding on the design and capture without opening individual crops or guessing which area the finding describes.

#### Decisions

Use the existing PNG codec and built-in digit glyphs. Keep existing schemas and hosting, replace hosted discrepancy crops with marked captures, and retain older report compatibility.

## 0.181.0 — 2026-11-08

### feat(pair)!: host Visual QA images in a private evidence repository

#### What changed

Publish commit-pinned inline reference, screenshot and finding-crop images through a separate evidence App. Version 3 receipts bind the image repository, commit, Git blob hashes and sizes; the gate verifies them with a read-only evidence token. Older receipts retain their validation.

#### Why

Private-network image URLs cannot render inline in GitHub reviews. A separate private repository makes images visible to authorized viewers while keeping product contents write permission away from the QA App.

#### Decisions

The broker scopes evidence tokens to one repository and the QA caller. Publication refuses configuration, privacy, permission, immutable-path, push and verification failures, journals commits for reruns and bounds ref-race retries. Founder provisioning, libexec rollout and manual retention are documented.

## 0.180.0 — 2026-11-08

### feat(pair)!: post one human-first Visual QA review per commit

#### What changed

Publish once after all screens are assessed, editing the authenticated head review on reruns and retiring it when the aggregate event changes. Fold exact rounds, findings, crop regions and evidence links into review markers consumed by status, landing and the gate. Select the latest version 2 round by marker order, including batches whose receipts share a timestamp. Preflight the complete marker-bearing body before GitHub writes, exclude obsolete scenario identities from the active review, and encode marker strings without changing decoded data. Keep per-round receipts and version 1 compatibility, and store the fingerprint after publication.

#### Why

Per-round reviews overwhelmed human readers and hid findings from all but the newest scenario. QA publication also changed watch inputs and triggered redundant launches.

#### Decisions

The protected helper accepts round identifiers only. Coverage and diagnostics remain in private reports. The founder deploys the released Pair helpers to the protected QA installation; this lane does not deploy them.

## 0.179.0 — 2026-11-08

### feat(pair): show screens and flow in pull request bodies

#### What changed

PR bodies present What, Why, flow, Screens, Decisions and Checks. The generated body job requires the universal headings and either a Mermaid block or `No flow change.`. Pair requires author screenshots for a current trusted UI classification and reads red-commit evidence from Checks, with Verification as a legacy fallback.

API push can publish the first orphan `pr-pictures` commit with its full tree and no parents. The implement skill captures base and branch screens with the repository’s e2e recipe, stores them under the author branch’s directory, and embeds before → after images separately from independent QA evidence.

#### Why

UI pull requests need visible author evidence and an explicit flow decision without losing test-first verification or requiring a person to bootstrap picture storage.

#### Decisions

The generated workflow enforces universal body requirements without new permissions. Pair enforces UI Screens using its existing trusted attestation. Contract version 2 and the 60-line body limit remain; ordinary parent-based API publication is unchanged.

## 0.178.0 — 2026-11-08

### feat(watch): signal unavailable required Visual QA scheduling

#### What changed

Status alerts and doctor checks report a required Visual QA check without a scheduling watch. Watch enables scheduling from the repository checkout by default and refuses startup when required QA lacks scheduling, trusted configuration or a QA lane identity. `--no-visual-qa` preserves an explicit diagnostic opt-out and is forwarded by watch services.

Watch heartbeats and status include the scheduling mode beside the CLI version. Older heartbeats remain readable with an unknown mode.

#### Why

A required Visual QA check can otherwise leave every PR waiting without reporting that no watch can publish it.

## 0.177.0 — 2026-11-08

### feat(watch): persist repository watches as launchd services

#### What changed

Added watch-service install, start, stop, status and attach commands on macOS. Coordinators attach to saved stdout and stderr offsets while launchd owns the watch independently of their sessions. Status exposes service state and the running Foreman version. Service identities encode repository components without collisions and refuse plists belonging to another repository.

#### Why

A coordinator output-reader timeout must not restart the watch or cut across detached Visual QA work. Intentional stops remain disabled until explicitly started, and foreign watches are left alone.

#### Decisions

Follow issue #999 decisions D1 and D2: LaunchAgents start at login, retain the install-time environment and checkout, and leave detached QA and PR-check runners to finish. Live launchd validation belongs to the coordinator after merge.

## 0.176.0 — 2026-11-08

### feat(visual): make acceptance-only PRs explicit under required QA

#### What changed

Acceptance-only heads with intact evidence publish `action_required`, listing the acceptance inputs and required founder bypass. Pair readers, schemas and the CLI accept the non-passing result; the CLI exits 1. Mixed changes and degraded evidence keep failing. The command reference and enforcement guide require an explicit coordinator `visual-gate` invocation after Pair review succeeds, since automated runs hold unknown attestations at preview, and explain recording the founder bypass in the linked issue body with the head SHA.

#### Why

Acceptance changes are evaluated against default-branch acceptance and need an explicit, auditable founder path under a required Visual QA check.

#### Decisions

Require every changed file to be an acceptance input. Preserve generic unknown handling; Pair failure or pending takes precedence only on the new acceptance-only branch, as authorized in issue decision D1. No bypass authority, automatic merge path or ledger field is added.

## 0.175.1 — 2026-11-08

### fix(pair): accept Visual QA reproduction for visual-only Bugs

#### What changed

Refine accepts the Visual QA reproduction bug marker only for Bugs with declared scenarios and UI-only mapped touches. Pair waives red commits for those plans with a current UI attestation and a required Visual QA gate. Non-exempt closing issues retain red-first evidence.

#### Why

Visual-only fixes can use their scenario reproduction without adding presentation tests that repository specifications forbid.

#### Decisions

Pass trusted visual policy through refineApply’s existing draftGaps context, as authorized by D1. Reuse Pair’s QA evaluator to validate classification without adding a public interface or parsing Foreman policy in Pair.

### fix(pair): prevent the concurrent QA publication regression from hanging

#### What changed

Race the concurrent publication's fetch gate against the first invocation's result, reporting its status and stderr when publication settles early. Always release and await that invocation during cleanup. Cover a failed publication that never reaches the gate.

Give the synthetic publication lab an explicit empty environment and refuse unexpected host QA transport. Concurrent publication still creates exactly one comment and one approval.

#### Why

The lab inherited the implementer lane's QA launcher and delegated publication to the host helper. Its refusal left the fetch gate unresolved until the required suite timed out.

#### Decisions

Keep the fix in the test lab. Production publication behavior and policy are unchanged, and coordination uses promises without sleeps, deadlines or retries.

## 0.175.0 — 2026-11-08

### feat(lint): warn about visual acceptance that cannot certify coverage

#### What changed

Lint warns about scenario checks without full-viewport screenshots, reference PNG sizes that differ from the scaled viewport, and readable references without a PNG header. Snapshot evidence adds optional image dimensions and full-viewport check ids.

#### Why

Regional captures and cropped references cannot certify visual coverage. Reporting them during lint surfaces unusable acceptance before a PR depends on it. Older snapshots remain valid and warnings preserve lint success.

## 0.174.5 — 2026-11-08

### fix(watch): back off review-independent Visual QA holds

#### What changed

Permission and lane configuration holds ignore review-only fingerprint changes and retry with exponential backoff, within the existing six-attempt limit. New heads and review-dependent holds retain their existing retry behavior.

#### Why

Review changes cannot resolve missing check publication permission or invalid lane configuration. Backoff avoids repeated launches while allowing a repaired environment to take effect without restarting watch.

## 0.174.4 — 2026-11-08

### fix(doctor): report missing check publication permission

#### What changed

Doctor reports a required `checks-write` identity check for repositories whose default-branch configuration declares `visual_qa` or `pr_check`. It reuses the existing installation read, reports missing and uncertain permissions, and points to setup step 4.

#### Why

A read-only Foreman App could pass doctor while visual attestation remained held because the App could not publish checks.

### fix(pair): wait for shadow Visual QA before landing UI PRs

#### What changed

Merge planning disarms already-armed auto-merge or defers arming while a UI head's Visual QA check is missing or pending, even when GitHub does not require it. Landing polls within its existing timeout and reports QA outstanding when the wait expires. Pair lifecycle guidance and host references describe this bounded shadow wait.

#### Why

Arming auto-merge before shadow QA finished could merge a UI PR before assessment and repair produced a verdict. Non-UI heads and repositories without a QA role retain their existing lifecycle. GitHub-required gates remain a separate founder setup step.

## 0.174.3 — 2026-11-07

### fix(pair): give the QA assessment backend its account USER

#### What changed

The QA assessment's Claude backend environment now also carries `USER` and `LOGNAME`, set from the helper process's own account (`os.userInfo()`), next to `HOME`, `PATH`, `LANG` and `TMPDIR`.

#### Why

On macOS, Claude Code finds its keychain login by account name. The QA helpers start from `env -i`, so the backend had no `USER`. Claude answered "Not logged in" and exited 1, and every founder-channel assessment failed with "QA assessment helper failed", blocking the pilot repository's required Visual QA check.

#### Decisions

- The value comes from the process identity, not inherited environment, so a caller cannot name another account.

## 0.174.2 — 2026-11-07

### fix(pair): carry pnpm setup configuration into replay recipe commands

#### What changed

When `qa-replay run|session --setup-argv` runs a pnpm install, the runner now exports that argv's `--offline`, `--store-dir` and `--config.*` settings as `pnpm_config_*` variables to setup, launch, doctor, drive and cleanup. Other setup executables add nothing.

#### Why

The pilot repository's replay recipe runs its serve command, which runs `pnpm build`. Inside the replay's scrubbed environment, pnpm checked dependencies against its default store, saw `node_modules` installed from the boundary's private store, tried to purge it and aborted without a TTY. Every UI replay then waited until its budget expired, so no pilot UI PR could pass the required Visual QA check.

#### Decisions

- The fix lives in qa-replay, not the diagnostic boundary, because qa-replay builds the recipe environment from a fixed set of keys and drops the boundary's environment.
- Export matching configuration instead of turning off pnpm's dependency check, so a recipe's own pnpm calls stay verified and offline.

## 0.174.1 — 2026-11-06

### fix(doctor): use portable shell test for replay access probes

#### What changed

Replay access probes use the POSIX shell's built-in `test` for read, execute and write checks on macOS and Linux. The sudo argv shape, answer parsing and doctor statuses stay unchanged.

#### Why

macOS has no `/usr/bin/test`, so the probes incorrectly reported readable files as inaccessible and could conceal diagnostic write access. A real-shell regression covers readable temporary files and the Node executable; existing injected cases cover denied and allowed writes.

## 0.174.0 — 2026-11-06

### feat(qa): install replay dependencies offline in the private clone

#### What changed

UI replay validates the PR head's pnpm seed, then defers the offline install until qa-replay has cloned the app and frozen trusted inputs. Failed installs, missing seeds and unsupported lockfiles block the environment without spending QA repair rounds. Dependency material and caches are removed with diagnostic scratch.

#### Why

Real web apps need their dependencies before the replay recipe can launch them. Installing in the boundary checkout alone does not populate qa-replay's independent clone.

#### Decisions

Reuse the diagnostic seed path and a generic Pair `--setup-argv` option. UI replay refuses online npm installs. The coordinator's recorded pnpm experiment is the live feasibility evidence; this lane uses synthetic tests only.

## 0.173.0 — 2026-11-06

### feat(coordinator): start Visual QA scheduling with watch

#### What changed

The coordinator starts watch with `--run-visual-qa <checkout>` alongside PR checks. Its permitted invocation matches, and the existing command consistency check requires all three scheduling flags on every coordinator watch command.

#### Why

Enrolled PR heads need automatic classification, gate refresh and UI replay without a separate watch invocation. Repositories without `visual_qa` remain unenrolled.

## 0.172.0 — 2026-11-06

### feat(visual): run independent QA replay for each UI head

#### What changed

UI heads now run trusted-input diagnostic replay, founder-only assessment, round publication and the QA gate under a machine-wide QA slot. Published decisive rounds survive retries; waiting, bounded resumption and cleanup failure use the existing ledger and watch recovery.

#### Why

Enrolled UI heads need fresh independent verdicts instead of the replay environment stub, including heads pushed by QA repair.

#### Decisions

Keep the diagnostic lease at 15 minutes plus 120 seconds and the existing six-attempt cap. Publish a failed gate only when an attested recorded round failed. Restart watch after upgrading; provisioned heads carrying the old environment stub need one explicit run. Live host verification remains a coordinator step after merge.

## 0.171.0 — 2026-11-06

### feat(visual): add QA slot leases and waiting recovery states

#### What changed

Add a machine-wide Foreman QA slot with owner identity, renewable leases and locked atomic writes. Visual QA rows support resource waiting, terminal cleanup failure, published rounds and a run deadline. Watch prioritizes waiting heads when capacity is free and status never treats waiting or failed cleanup as success.

Restart watch after upgrading. Downgrading after a ledger records `resource_waiting` or `cleanup_failed` makes the ledger unreadable until those rows are removed.

#### Why

The replay runner needs durable scheduling primitives that retain capacity after its founder process dies and preserve published work across waits and recovery. Real replay integration remains #959.

## 0.170.0 — 2026-11-06

### feat(diagnostic): configure and doctor-check the QA replay install

#### What changed

Add optional founder-local `qa_replay` paths and a separate replay slot count. Doctor checks trusted tree ownership, mode bits and diagnostic access, reports the installed Playwright version and fails readiness when a configured install is unsafe or cannot be inspected. Replay configuration is stripped from the diagnostic boundary identity.

#### Why

Unattended UI replay needs configured trusted installs that PR code cannot change between runs. The founder can provision them and use doctor to identify repairs before enabling replay scheduling.

## 0.169.0 — 2026-11-06

### feat(qa)!: hand assessment evidence to QA only from founder Foreman

#### What changed

Split protected QA serving into lane and founder channels, add bounded founder assessment and lane publication transports, and verify the optional founder helper with doctor. Document the separate wrapper, sudo rule, trusted-copy updates and remaining replay-evidence risk.

#### Why

Lane-supplied evidence cannot establish independent QA. The founder hand-off follows #958 D1 and removes the lane-boundary request limit for the #959 replay pipeline.

## 0.168.0 — 2026-11-06

### feat(diagnostic): relay replay artifacts and extra trusted commits

#### What changed

Programmatic diagnostic requests can opt in to replay evidence relay, with independently enforced file and byte caps, typed refusals and truncation, private retained files and reconciled summaries. Requests can also carry validated extra commits in the existing Git pack while keeping the run checkout unchanged.

#### Why

The visual QA pipeline needs intact replay files and default-branch recipe inputs inside the diagnostic boundary. Existing CLI diagnostics and PR checks keep their default behavior.

## 0.167.1 — 2026-11-06

### fix(pair): preserve reviewer approval after comment reviews

#### What changed

The Visual QA gate and `status-qa` ignore reviewer App COMMENTED reviews when selecting its latest approval state across all heads. Dismissals, change requests and approvals on another head still block. The QA App keeps its latest non-pending review rule.

Pair posts APPROVE for a bot-mode comment verdict without findings, while retaining the recorded verdict and existing loop and landing decisions.

#### Why

The gate fix repairs the sequence seen on #934, where a review-thread reply superseded a current-head approval. The clean-round APPROVE event follows the founder's policy in #962 D1, narrowed to the reviewer App by D2.

## 0.167.0 — 2026-11-05

### feat(visual): schedule per-head QA classification and gate refresh

#### What changed

Added `run-visual-qa`, optional watch scheduling, durable bounded QA attempts and recovery, QA events and advisory status rows. Reused the existing identifier-only QA helper transport.

#### Why

Every enrolled same-repository default-branch PR head needs classification and gate refresh, including late reviewer approvals. Non-UI successes publish a gate; UI work explicitly reports the missing replay environment until the later rollout splits.

## 0.166.0 — 2026-11-05

### feat(pair): route merge planning and landing through both reviewers

#### What changed

Merge planning reports outstanding roles and evidence. Landing waits for pending QA within its existing budget, distinguishes QA outstanding from CI failures, and the lifecycle repairs QA findings through continued full reviews within existing rounds and wait budgets. Both hosts document the same outcome and hand-back semantics.

#### Why

Visual findings require repairs and fresh independent QA on the replacement head. Sending them to CI reruns cannot resolve them.

#### Decisions

Reuse the shared QA reader and evaluator. Enforce outstanding QA only where Visual QA is an actively required check; retain advisory shadow policy, standalone behaviour and the external-disarm outcome. Keep finding history and acceptance references on GitHub.

## 0.165.0 — 2026-11-05

### feat(pair): report pinned code and QA reviewer status

#### What changed

Add the lane-side `status-qa` command and version 1 `qa-status` interface on both hosts. Report both roles, current-head findings, authenticated receipt verdicts and outstanding evidence from the review job and GitHub. Ship the schema and module through distribution and release.

#### Why

Implementers need one pinned-head answer that exposes missing independent approval and QA findings without reading the QA account’s private files or waiting circularly on the aggregate gate.

#### Decisions

Keep existing status and landing commands unchanged. Authenticate QA records with App ids from the protected helper’s ping and reject stale records as approvals. This read model does not start QA or repair work.

## 0.164.0 — 2026-11-05

### feat(doctor): diagnose visual QA issuer pins

#### What changed

Doctor checks the QA helper's served reviewer, Foreman and QA App ids against local identity configuration and validates every required Visual QA issuer. CI-profile diagnoses unpinned or incorrect QA issuers while preserving unrelated required contexts.

#### Why

Operators need read-only evidence that Visual QA branch rules and the protected QA account agree before requiring the gate. Repositories without QA identity keep their existing reports; repositories without visual QA can leave optional gate pins unset.

#### Decisions

The pin check accepts an optional trusted visual-policy flag from doctor because machine identity and required-check sources alone cannot identify a configured policy before gate enrollment. The flag defaults to false; live required Visual QA entries independently establish enrollment.

## 0.163.0 — 2026-11-05

### feat(qa): gate visual changes on independent approvals and verified evidence

#### What changed

Add the QA account's deterministic `gate` helper and versioned answer. Publish one `Visual QA` check per head from App-pinned reviews, Pair status, Foreman classification and locally verified publication receipts. Serialize PR evaluations and refuse changed inputs before publication.

Add `foreman visual-gate` to refresh classification and invoke the QA helper through the existing lane boundary. Distribute the command/schema to both hosts and document account pins, pending/failure outcomes and rollout limits.

#### Why

UI merges need independent current-head approvals and complete inspectable evidence. Non-UI work requires reviewer approval and Pair success without a nonexistent QA round. Explicit invocation refreshes state until watch integration; live branch rules remain separate.

## 0.162.0 — 2026-11-05

### feat(visual): publish head-bound classification attestations

#### What changed

Add `visual-attest` to derive trusted PR classification, validate UI obligations through installed Pair and publish an idempotent Foreman App check on the head. Ship the versioned Pair attestation interface and CLI result schema. Reserve Visual QA contexts as PR-only for repositories declaring `visual_qa`.

#### Why

The QA gate needs an auditable, trusted classification without reading Foreman's local state. PR-only checks must not hold default-branch health or release recovery open.

#### Decisions

Bind the merge base and canonical policy/evidence digest without the default-branch tip. Reconcile lost create responses and update the newest matching App-issued run in place. Unknown or degraded evidence remains unknown. Completed-run PATCH acceptance remains a coordinator post-merge check.

## 0.161.0 — 2026-11-05

### feat(refine): enforce trusted visual scenario readiness

#### What changed

Refinement briefs include trusted visual policy and scenarios when configured. Apply reports missing, invalid, unresolved and unvalidated visual scenarios through readiness gaps. The explicit --validate-visual flag runs Pair for live apply; dry runs preview without starting it or reading reference bytes.

#### Why

UI implementers need their required accepted states before launch. Refinement now enforces the trusted scenario coverage already used by plan, while repositories without visual policy keep their existing behavior.

## 0.160.0 — 2026-11-05

### feat(plan): report trusted visual obligations and flagged Pair validation

#### What changed

Plan reports visual obligations from actual PR paths and trusted policy, with explicit Pair validation through `--validate-visual` and a process-free preview. Acceptance edits invalidate affected obligations; missing evidence and validator failures remain owed.

#### Why

The later visual merge gate needs obligations and per-head review identities that PR edits and label changes cannot bypass.

#### Decisions

Classification stays pure and separate from optional process execution. Reference bytes are re-read at the pinned default-branch SHA and verified before temporary materialization. Repositories without visual policy keep their existing output.

## 0.159.0 — 2026-11-05

### feat(contract): read trusted visual QA policy and evidence

#### What changed

Accept optional visual QA mappings, capture declarations, binary reference digests and recipe checks at the pinned default-branch SHA, and report six visual lint warnings. Opted-in snapshots also retain PR head SHAs. Existing snapshots and repositories without the policy keep their behavior.

#### Why

Later classification and refinement need trusted visual inputs that a PR branch cannot replace. Evidence reads remain read-only and start no process.

## 0.158.0 — 2026-11-05

### feat(qa): publish verified private evidence for every verdict

#### What changed

Add a protected QA publisher, publication receipt schema and private file-server delivery. Every QA outcome receives a stable PR report and a corresponding review, with immutable evidence folders and earlier-round history. Durable write intents and marker reconciliation prevent duplicate approvals after lost responses.

#### Why

The founder needs retrievable comparisons, crops, recordings and capture diagnostics for every QA decision. The future gate needs verified publication evidence from GitHub.

#### Decisions

Use the founder-selected private-network file server and account-only configuration. Serialize publication per PR, reconcile uncertain creates before retrying, and retry known comment edits by ID. Verify every served file before posting links. Private-network provisioning, audience validation and post-close cleanup remain operator/coordinator work.

## 0.157.0 — 2026-11-05

### feat(qa): isolate visual assessment and publication identity

#### What changed

Add optional QA account launcher delegation, a protected assessment entry, repository-scoped broker QA tokens, assessment identity provenance and doctor probes. Preserve direct assessment and existing configuration when QA is absent.

#### Why

Visual QA needs its own trusted role and App identity, independent of implementation and code review. Model tools and application execution must receive no GitHub publication credentials.

#### Decisions

Delegate bounded evidence rather than executable paths; store reports privately in the QA account. Live accounts, Apps, helper installation and the real sudo caller-refusal check remain founder provisioning in #894. Application execution stays in the diagnostic boundary; publication is separate work.

### docs(pilot): explain shared drift in variant declarations

#### What changed

Document how variant declarations name every element with drift recorded on their baseline and separately state what remains in scope. Include synthetic width and state acceptance fragments.

#### Why

Incomplete shared-drift lists cause duplicate findings, while broad exemptions can hide differences specific to a variant's width or state.

## 0.156.0 — 2026-11-04

### fix(pair): retry infrastructure-blocked repair rounds without another round charge

#### What changed

Allow one explicit retry of a repair round blocked by infrastructure, preserving its commit and evidence. Charge retry actions and elapsed time without spending another round. Keep interrupted retry charges and refusal boundaries unchanged.

#### Why

An unavailable verifier could previously spend a repair round and then refuse an explicit retry, forcing operators to restart the loop.

### feat(pair): scope visual references to one viewport

#### What changed

Add optional `reference.scope: "viewport"` to visual QA scenarios. A full-viewport capture can establish complete detail coverage alongside supporting scroll, region or click captures, including in stored assessments consumed by repair. Supporting captures alone remain partial, and discrepancies still fail assessment.

#### Why

A reference of the first viewport should allow a clean scrolled panel to pass and repaired findings to resolve. Existing declarations retain their coverage behavior and review identity.

## 0.155.1 — 2026-11-04

### fix(pair): fail visual assessments on visible discrepancies despite coverage gaps

#### What changed

Validated visual discrepancies produce a failed assessment even when evidence for other details or states is incomplete. Failed reports retain coverage gaps in limitations. Repair loops preserve prior unresolved findings without current matches, including their round open ids.

#### Why

Incomplete data states hid actionable visible discrepancies behind an inconclusive verdict. Allowing those assessments to fail must also keep findings on uncovered details open for later verification.

## 0.155.0 — 2026-11-04

### feat(pair): capture scrolled and clicked content in visual QA

#### What changed

Reviewed replay checks can declare named container scrolls and clicks. Screenshot requests can combine those names and a region, with click-before-scroll execution, restored scroll offsets and persistent click state. Assessment exposes the reviewed names within its existing inspection caps and retains the captures as supporting evidence.

#### Why

Visual review needs evidence of content below a container fold and content revealed by an interaction, without accepting reviewer selectors or scripts.

#### Decisions

Keep both serialized schemas at version 1 with optional fields. Supporting captures do not certify full-viewport coverage or enter deterministic reference comparison.

## 0.154.0 — 2026-11-04

### fix(pair): forward declared recipe credentials through repair verification

#### What changed

Repair resolves the selected check's credentials from its pinned recipe and forwards their invoking-environment values to replay and assessment children. Missing, empty or reserved credentials refuse before admitting a new round or retry attempt. Scenario children retain the existing environment allowlist, and credentials stay out of repair state and reports.

#### Why

Credential-declaring checks previously blocked every repair verification after spending a round because repair dropped their credentials from child environments.

### feat(pair): resolve repair findings individually within a detail

#### What changed

Repair assessments match findings by reference-region overlap or hash identity, resolving corrected findings even when their acceptance detail still has other discrepancies. Status and handoff list resolved, open and new finding ids for every round. Legacy journals remain readable and validate under their original rule.

#### Why

Whole-detail resolution hid partial repair progress and accumulated stale findings when descriptions changed.

#### Decisions

Keep assessment verdicts and finding identity unchanged. Persist optional match ids and recompute them during validation; blocked and inconclusive assessments resolve nothing.

## 0.153.3 — 2026-11-04

### fix(pair): start visual QA sessions on the declared page and let covered details fail

#### What changed

A replay `session` performs the selected check's captures that precede its first screenshot before it reports readiness, so reviewer inspection starts on the declared page. The assessment reviewer is told that coverage status means evidence completeness, so a detail with visible drift is covered and its mismatches are discrepancies.

#### Why

In the second supervised pilot calibration run, an inspection screenshot showed a different, still-loading page under the declared state, and the reviewer marked fully visible details as partial whenever they had drift, so no assessment could fail.

#### Decisions

Session setup replays exactly the captures before the first screenshot; later navigation stays a reviewer request. Coverage rules in code are unchanged.

## 0.153.2 — 2026-11-04

### fix(pair): let visual assessment reach verdicts when reviewer output is sound

#### What changed

`qa-assess` accepts measurement evidence beside cited screenshots in coverage and discrepancies, lists the pinned check's inspection names in the reviewer input, opens no replay session when every request is refused, separates non-blocking reviewer `notes` from blocking limitations, tells the reviewer the approved design is authoritative, segments tall reviewer crops into 1024-pixel pieces within the 16-crop cap while keeping a crop for every changed area and allows each reviewer call five minutes.

#### Why

In the first supervised pilot calibration run every assessment was inconclusive even though the reviewer found real drift: valid findings that also cited the text measurement were dropped, inspection names had to be guessed, informational remarks blocked verdicts and tall pages were reviewed downscaled.

#### Decisions

`notes` is optional in `qa-assessment.schema.json`, so stored results stay valid. Measurements keep the merged difference boxes; only reviewer crops are segmented. Inspection options come from the pinned check, loaded before the first reviewer call.

## 0.153.1 — 2026-11-04

### fix(pair): merge visual assessment difference regions so real mockups stay reviewable

#### What changed

`qa-assess` merges changed 16-pixel tiles into one bounding box per connected area and reports at most 16 difference regions per full-viewport comparison, banding the rest horizontally without dropping coverage. Region crops use the merged boxes, and the reviewer input is written over multiple lines.

#### Why

Each changed tile used to become its own region. A real mockup with simulated content differs almost everywhere, so the reviewer input reached hundreds of kilobytes on one line, the reviewer could not read it and every pilot case came back inconclusive.

#### Decisions

Areas use 4-neighbour connectivity on the tile grid. Beyond 16 areas, equal-height bands aligned to the tile grid bound the count. The result schema is unchanged.

## 0.153.0 — 2026-11-03

### feat(pair): recheck visual findings after bounded repairs

#### What changed

Add standalone qa-repair start, submit, status, resume, cancel and validate commands, a versioned private journal and a structured implementer handoff. Submitted commits receive independent replay and assessment, with evidence-bound resolutions and durable time, action and round budgets.

#### Why

Visual repairs need independent verification for every changed commit while retaining unresolved findings and previous evidence across interruption and cancellation.

#### Decisions

Use an explicitly supplied linked disposable worktree and the existing sibling executable interfaces. Keep mechanical ownership and budget transitions in Pair, with no GitHub publication or implementer launch.

## 0.152.0 — 2026-11-03

### feat(pair): assess visual evidence with private regional reports

#### What changed

Add standalone `qa-assess.mjs` and the versioned `qa-assessment` interface. Assessments validate historical replay provenance, compute PNG differences, consult an isolated vision reviewer and derive coverage-sensitive verdicts. Every produced verdict has a private browsable report with images, crops, measurements, findings and recordings. Early replay failures and inspection termination retain useful blocked or inconclusive reports; regional screenshots supplement full-viewport coverage. Recording links identify the producing session and label session-relative timing without invalid media seeks.

#### Why

The visual QA pilot needs independent design assessment and reports the founder can inspect, including approvals and disclosed capture failures.

#### Decisions

Only account-level Claude vision reviewer configuration is accepted. Bounded inspection uses the existing replay executable protocol, always finalizes and validates its evidence. Synthetic grading exercises verdict, report and trust boundaries without a live model or production repository.

## 0.151.0 — 2026-11-03

### feat(pair): replay historical UI states with private evidence

#### What changed

Add standalone plan, run and bounded reviewer sessions for exact historical web commits. Recipes pinned to full commit SHAs, isolated process groups, standard browser-cache discovery and pinned browser settings and a cross-repository QA slot produce private, digested evidence manifests. Include a synthetic application and capture driver, schema, distribution assets and failure/recovery coverage.

#### Why

Visual QA needs reproducible historical evidence without an open PR or GitHub writes. The replay records which implementation, reference, fixture, recipe, environment and state produced each artifact and whether cleanup succeeded.

#### Decisions

Run recipe scripts from the reviewed revision outside the historical checkout. Use Node's built-in SQLite transaction lock to serialize atomic slot-file replacement without a second stale-owner race. Browser execution uses a separate process group behind the capture protocol so forced cleanup also reaches browser children. Real Playwright fidelity and the credential-free QA account remain the supervised pilot's responsibility.

## 0.150.0 — 2026-11-03

### feat(pair): define and validate visual QA scenarios

#### What changed

Add the version 1 QA scenario schema and read-only validator with structured findings and review identities. Ship both in standalone Pair distributions and document synthetic populated and unavailable-reference examples. Preserve upgrade and rollback plans from older format-2 distributions that predate the QA assets.

#### Why

Historical visual QA needs explicit, pinned implementation, reference, state, environment and acceptance inputs before later replay or assessment can run.

#### Decisions

Keep the interface in Pair, separate evaluator metadata from QA-visible fields, and refuse unavailable references. No Foreman runtime or tracker contract changes.

## 0.149.2 — 2026-11-03

### fix(diagnostic): skip later runs after a budget timeout

#### What changed

A diagnostic step that times out exhausts the shared budget, so later runs
report `skipped: "budget"` even when the wall clock still shows time remaining.

#### Why

A step timeout could complete before the wall clock reached the budget deadline,
allowing another run to start. The existing descendant cleanup and evidence test
now freezes the clock to reproduce that ordering and keeps all its assertions.

## 0.149.1 — 2026-11-03

### fix(lanes): name an unreadable boundary module

#### What changed

The founder execution guard and doctor name the boundary module when the lane user cannot read it, with guidance to use a readable Foreman install. A readability check runs as the lane user only after an exit-1 boundary failure with empty stdout.

#### Why

Node cannot load the boundary module from a source checkout in a private founder home. The generic probe failure previously sent the founder to a doctor check that gave no explanation.

## 0.149.0 — 2026-11-03

### feat(pair): read roles from a protected machine config

#### What changed

Pair and Foreman inherit role settings from `/etc/pair/config.json` below user configuration. Both refuse files not owned by root, writable by group or others, or containing invalid or non-role keys. Review results retain the source of configured model and effort.

#### Why

The founder can configure lane and delegated reviewer roles in one protected file without allowing lane-writable inputs to choose the reviewer.

#### Decisions

The shared path is fixed. Account configuration remains private; the founder creates the optional file after release. Resume retains launch-time roles.

## 0.148.1 — 2026-11-03

### fix(broker): retry transient readiness and Pair publication failures

#### What changed

Retry transient token readiness reads within the existing three-read, 2.75-second budget. Report sanitized key read, JWT, mint request and readiness failures to callers and the usage log. Pair API publication retries pre-request broker failures and EPIPE with bounded backoff, and counts failed final fetches within its sync budget.

#### Why

Transient broker failures aborted lane publication, sometimes after the remote branch was already published, without identifying the failing stage.

#### Decisions

Keep minting's existing transport retry policy and per-call repository token scope. HTTP failures from the publication request still fail immediately. Exhausted publication retries do not add remote-tree rerun detection.

## 0.148.0 — 2026-10-26

### feat(diagnostic): prepare missing seeds for enrolled repositories

#### What changed

Founder-owned per-repository enrollment enables startup and exact-commit pnpm seed preparation for live diagnostics and local PR checks. Previews and readiness reads stay read-only. Manual and automatic preparation share bounded ownership, validated staging and atomic publication; completed seeds are preserved. Batch cancellation stops subsequent repositories, and local PR checks hold preparation failures until an explicit retry.

#### Why

Dependency changes should not require recurring founder maintenance once the repository is enrolled.

#### Decisions

Immutable claim generations with process-start identity prevent delayed recovery from removing a successor. Preparation stays in the protected founder process; the diagnostic account continues to consume offline copies without credentials. PR checks prepare before their read-only probe, with a separate preparation cap.

## 0.147.1 — 2026-10-26

### fix(broker): verify installation tokens before returning credentials

#### What changed

Lane and reviewer token requests verify repository readability with the minted token before answering. Only HTTP 404 is retried, with three bounded reads and short pauses. Usage reasons distinguish retry success and readiness exhaustion. The documented Git helper reports a failed broker call once to stderr without emitting a credential.

#### Why

Freshly minted tokens may briefly fail repository reads. Withholding them until a successful read prevents an unready token from reaching a lane or reviewer. This synthetic evidence does not establish the cause of earlier Git failures. Installing the updated helper remains a founder step.

## 0.147.0 — 2026-10-26

### feat(distribution): fetch and verify portable releases

#### What changed

Add `foreman install-distribution` with a read-only preview and explicit `--apply` to fetch, checksum, safely extract and verify the matching portable distribution. Print host installation plans with registered previous releases, leaving their execution to the founder. Reuse the doctor's registered-distribution reader.

#### Why

Updating the npm CLI does not update Pair. The command automates the repeated download and verification steps while retaining old releases for rollback.

#### Decisions

Use `--release X.Y.Z` for deliberate release selection, following #869 D1; global CLI version handling is unchanged. The checksum checks corruption against the same release, without claiming artifact authentication.

## 0.146.0 — 2026-10-26

### feat(doctor): warn when registered Pair distributions differ from Foreman

#### What changed

Doctor compares the registered Claude and Codex distribution receipts with the running Foreman version and prints the matching release asset and replacement plan commands. Known drift warns without blocking readiness; unavailable metadata remains unknown. Setup documentation explains the separate Pair upgrade.

#### Why

Global npm upgrades refresh Foreman and coordinator skills but leave Pair registered to its previous distribution, even when Pair's own version has not changed.

#### Decisions

Check only coordinator and implementer hosts already probed by doctor. Preserve unknown status when another host has known drift, so missing evidence cannot receive the warning exemption.

## 0.145.0 — 2026-10-25

### feat(diagnostic): warn about unlisted seed checkouts

#### What changed

Doctor reports a non-blocking missing pnpm seed checkout entry and names the configuration and founder preparation fix. Missing seed refusals also name the absent entry. Setup and command documentation explain the warning.

#### Why

Repositories omitted from the seed checkout list previously appeared healthy until a diagnostic needed an unprepared seed.

## 0.144.2 — 2026-10-25

### fix(reconcile): stop repeating completed PR verification

#### What changed

Record clean full merged-PR verification in the local ledger and suppress repeat reconcile actions. Incomplete verification remains eligible for retry. Keep the newest 100 completion records and accept older ledgers without the optional array. Completion records stay internal and are omitted from `lanes --json` to preserve its published schema.

#### Why

Recent merged PRs kept generating verify actions after verification had completed, consuming coordinator work without new results.

## 0.144.1 — 2026-10-25

### fix(pair): remove landing happy-path test deadline

#### What changed

The Codex and Claude scripted landing cases run without a landing deadline and fail if fake GitHub reads exceed the snapshot sequence plus two reads. The 1 ms timeout unit reproduces the original deadline sensitivity and stays in those cases.

#### Why

Real subprocess startup under machine load could exhaust the five-second deadline before the scripted merged state. A read budget bounds runaway polling independently of machine speed, while existing timeout and refusal cases retain their coverage.

### fix(doctor): treat IPv6 link-local reachability as an informational gap

#### What changed

Lane network diagnostics accept a reachable host IPv6 link-local probe when all blocking classes are blocked. Results name link-local and high loopback ports as informational gaps, while unavailable or malformed evidence remains unknown. Setup, isolation and command documentation describe the PF limitation and advise binding founder services to loopback.

#### Why

macOS PF does not filter connections to the host's own IPv6 link-local address. Reporting this gap as missing made a correctly installed rule fail doctor and obscured regressions in the other destination classes.

## 0.144.0 — 2026-10-25

### feat(approval): request founder login steps through bounded mobile approvals

#### What changed

Added persisted approval requests with bounded push retries, expiry, single-use authorization and exact-head required-status execution. Added coordinator AFK guidance and scenarios for trusted session replies and untrusted tracker text. Verification releases the approval lock, checkout preflight preserves unused authorization, status requests require configured PR verification, and used decided steps can be requested again.

#### Why

Login-only steps need to reach the founder while away and keep unrelated work moving. The displayed command binds approval to one request and PR head.

#### Decisions

Follow founder D1: reuse isolated verification without App publication and post through one narrow founder-login status endpoint. Host delivery and real founder execution are checked by the coordinator after merge.

## 0.143.1 — 2026-10-25

### fix(doctor): report missing lane commit status permission

#### What changed

`lane-token-scope` now requires broker-requested `statuses: write` alongside its existing repository and permission boundaries. Setup guidance names the App grant, installation acceptance and broker edit order, and records the accepted self-attestation trade-off.

#### Why

Broker-issued lane tokens use a fixed permission set. Omitting commit status write can leave locally verified PRs blocked with HTTP 403; doctor previously accepted that set. Confirmation of the deployed configuration and permission changes remain founder steps.

## 0.143.0 — 2026-10-25

### feat(doctor): probe lane network isolation

#### What changed

Doctor reports lane-network from throwaway TCP listeners probed through the lane boundary. Probes cover IPv4 and IPv6, choosing loopback ports below 49152. Setup documents the per-user macOS PF anchor under com.apple/, explicit test-service ports and a boot procedure for founder verification.

#### Why

Lane accounts need protection from the founder's local services, private LAN and tailnet. Missing or inconclusive evidence must not imply protection.

#### Decisions

The host firewall remains a founder step. Loopback ports 49152 and above stay open for test servers, also exposing founder services on those ports; doctor reports this informational gap and never certifies complete isolation. Public egress and allowed services receive manual verification; synthetic tests establish doctor classification only.

## 0.142.0 — 2026-10-25

### feat(lanes): allocate missing sequential resources on resume

#### What changed

Resume assigns missing sequential resources declared by the fresh lane block using the launch allocator. The prompt shows the new numbers, live resumes record them before reserving an attempt, and dry runs write nothing. Existing allocations are kept and non-sequential resources receive no number.

#### Why

A lane that gains a declared migration need mid-attempt needs the same checked allocation as a fresh launch, without a coordinator typing a number by hand. Failed tree reads and allocation changes during preparation refuse resume without spawning.

## 0.141.0 — 2026-10-25

### feat(supervision): rearm resolved environment hand-backs

#### What changed

Add `rearm --environment-resolved --pr <n>` for a handed-back lane with ledger cause `missing_environment` and no surviving lane process. Keep the issue and merge guards, pin the PR head, and leave the ledger and attempt count untouched.

Resume evidence identifies the person-owned environment step and the rearm route. The cause alone no longer asks for a correction to lane work; other recovery rungs retain precedence.

#### Why

Resolving a missing environment prerequisite should not require another harness attempt just to arm completed work.

## 0.140.7 — 2026-10-25

### fix(test): isolate fallback route variables from the suite

#### What changed

The shared hermetic test support removes ambient fallback route credentials,
model settings, and token limits before tests and their child processes run.
Tests that exercise routed lanes continue to set their own synthetic values.
The Pair discussion attribution test explicitly selects its primary provider.

#### Why

Running the suite inside a fallback lane inherited route settings that made
primary launch environment assertions fail. The suite now starts with the same
route environment regardless of the shell that runs it.

### fix(pair): report Git data API permission failure context

#### What changed

Pair API pushes report the method and endpoint, accepted GitHub permissions and working directory on HTTP 403, preserving the original error and exit status 2. Missing permission headers and unavailable working directories are explicit. Success responses parse the body after the included HTTP headers.

#### Why

Interleaved successful and failed lane branch publications did not retain enough evidence to identify the historical cause. These diagnostics make a recurrence actionable without retrying or probing after failure, as authorized by issue #846 D1.

## 0.140.6 — 2026-10-25

### fix(lanes): continue usage-limited PRs on unnumbered branches

#### What changed

Usage-limit relaunches can continue the single same-repository closing PR when its branch does not follow the lane naming pattern. Branches naming another issue and all existing continuation gates remain refused.

#### Why

The closing issue link identifies the existing work even when a lane or founder chose a different branch name.

## 0.140.5 — 2026-10-25

### fix(pair): make wrapper help exit successfully

#### What changed

Pair wrappers print usage to stdout and exit 0 for `--help`; push also accepts `-h` and handles help before other arguments. Invalid arguments retain exit status 2. Both host READMEs document help.

#### Why

Exploratory help probes should succeed without reading Git state or calling GitHub, so they do not stop an implementer lane.

## 0.140.4 — 2026-10-25

### feat(ci): add independent Linux process tests

#### What changed

Run the serial group and additional liveness and check-running tests on Linux on each main push and manual dispatch, using the pinned Node version and one file at a time.

#### Why

Catch Linux-specific process defects alongside the macOS suites.

#### Decisions

Use the existing CI_RUNS_ON pool with the established Ubuntu fallback. Keep the job outside main health and release gating until the coordinator promotes it after sustained passing runs.

### fix(refine): skip draft decisions already recorded on the issue

#### What changed

Refine apply matches recorded decisions by kind, date and full author identity, regardless of title changes. Skipped headings appear in dry-run and live output through the existing dropped list.

#### Why

Copied decisions with shortened, punctuated or missing titles previously appended duplicate decisions. The issue's existing text now wins.

## 0.140.3 — 2026-10-25

### test(tests): replace shared-pool deadlines with readiness gates

#### What changed

Sweep concurrency waits for its injected spawn boundary. Restart recovery waits for child progress lines, and diagnostic cancellation waits for a readiness filesystem event. Ledger and notices process concurrency, restart recovery, and diagnostic seed tests run in the serial group.

#### Why

Shared-pool scheduling and filesystem load must not exhaust fixed polling windows before a synthetic child becomes ready. Existing behavioural assertions remain intact.

#### Decisions

Move the whole diagnostic seed file to serial execution because splitting its cancellation case would require extracting the substantial seed and diagnostic boundary fixture. The other mixed files retain their shared cases and extract small common fixtures. Production lock and process timeouts remain unchanged.

### feat(ci): report pending enforcers backed by closed issues

#### What changed

Add `node scripts/check-pending-enforcers.ts [owner/repo]` to report each coordinator enforcer row referencing a closed or missing issue, and malformed pending references. Open issues produce no row findings. The read-only check exits 0 when clear, 1 for findings and 2 for usage or runtime errors.

#### Why

Pending enforcers must not remain hidden behind finished implementation issues. GitHub reads are injected for offline tests; this operator check stays outside CI and `pnpm check`.

### fix(process): preserve process identity through DST fallback

#### What changed

Read process start times from `ps` in UTC and parse them explicitly as UTC while retaining the C locale and inherited environment. Extend the existing locale regression with both occurrences of a repeated Europe/Madrid hour.

#### Why

Ambiguous local timestamps could be interpreted one hour early during daylight saving fallback. Cleanup then missed live diagnostic descendants, and launch admission treated a live lane as a reused PID and exceeded the process cap.

#### Decisions

Use the shared process timestamp fix authorized by issue #842 decision D2. Keep cleanup, admission and their existing assertions unchanged.

## 0.140.2 — 2026-10-25

### fix(test): wait for completed detached harness marker content

#### What changed

The detached-harness survival check waits for the marker to contain `done`, tolerating its absence while polling within the existing five-second deadline. A gated child reproduces the empty-file interval and an injected clock covers a writer that never finishes.

#### Why

File creation can become visible before its content, causing the survival check to fail even when the detached harness finishes successfully. The harness script and complete stdout assertion remain unchanged.

### feat(scenarios): reuse baselines and gate the regression pass by changed inputs

#### What changed

Evaluate the scenario baseline once and reuse its results for regression comparisons. Run the candidate regression pass only when the shared input path selection detects relevant changes, with explicit run or skip reasons locally and in CI. Explicit scenario regression commands always run. Renamed inputs retain their source paths in CI selection, and the regression test allows time to compute a cold baseline when selected alone.

#### Why

Avoid paying for duplicate baseline evaluations and unrelated regression passes on every repository check while retaining exact regression-target coverage.

#### Decisions

Select all source and contract changes conservatively, plus scenario, skill and shared toolchain inputs. Missing bases and diff failures run the pass.

### refactor(tests): use one serial test list

#### What changed

Local checks and CI select shared and serial Foreman tests through the runner using `test/support/serial-files.json`. Lane identity tests now run in the shared pool.

#### Why

Changing serial membership should require one list edit, with complete and disjoint shared discovery preserved across CI shards.

### refactor(tests): exercise Foreman through public entries

#### What changed

Remove test-only helper and data-type exports from Foreman. Tests observe the same behavior through commands, GitHub readers with fake responses, reducers and persistence boundaries, with literal expected values. Document genuine dependency-injection and mechanical-consistency exports.

Add a cheap test-only export audit to typechecking. It scans source and script consumers plus root package script values, includes test support as test code, and honors directly preceding documented seam markers.

#### Why

Refactors should not require retaining private APIs for tests. Independent expectations and assertions at public boundaries detect behavior regressions without exposing helpers.

#### Decisions

- Retain generated and injected process entries under D2: `fetchLaneTokenRepositories`, `runBoundary`, `runBroker`, `serveDiagnostic`, and `runClaudeLane`. Keep `cleanupOwnedClone` private and exercise cleanup through the public protocol.
- Keep `runInstallHook` and its tests through the package-script consumer rule in D1.
- Extend existing command/protocol injection parameters for resume, stop, diagnostic identity probes and broker registration; defaults retain production behavior.
- Move clone-cleanup and cleanup error-metadata coverage to the serial lane-identity suite. Preserve its serial classification in the central manifest after the serial-list consolidation; the CI workflow stays unchanged.
- Delete the unused `evidenceForIssue` helper. Named-PR acceptance and linked-versus-branch selection stay covered through the public evidence and GitHub reader entries.

#### Coverage inventory

The following former direct-helper tests now use public entries, stored data, independent fixtures, or existing equivalent coverage. Type-only imports derive their shapes from public function parameters or returns; their assertions are unchanged.

- `test/activity-report.test.ts`: “scheduled activity writes exactly one report within an interval”; “reports preserve activity and flag cause recurrences and attempts per merge with evidence”; “cause attribution includes earlier attempts even when the current lane no longer overlaps the window”; “missing configuration and invalid configuration write no reports”.
- `test/attempts.test.ts`: “recorded live launch refuses a retry ruling removed after preparation”; “rulings require identified diagnosis, cause, extension and the actual subject receipt”; “host limit blocks automatic and delegated retries while founder recovery stays explicit”.
- `test/authority-readiness.test.ts`: “routine membership stays explicit and excludes intake, closure and retries”; “empty store offers exact founder commands and human output without writing”; “coverage distinguishes repository, action, expiry, revocation and goal refusals”; “separate grants collectively cover every requested subject and action”; “recovery subjects are checked without broadening candidate grant targets”.
- `test/check-publish.test.ts`: “publishes each result as an App issue comment, with safe fields and an idempotent update”; “refuses stale and conflicting publications and ignores forged markers”.
- `test/ci-profile.test.ts`: “templates support pnpm, npm and repositories without packages, and preserve their body digest”; “doc paths only filter main pushes; title cancels only its PR and main runs remain independent”; “release guard prevents a stale commit from executing the release command”; “migration pins the issuer before removing the recognized dispatcher and keeps every context required”; “title template Bash accepts exactly the Conventional Commit titles accepted by the repository script”; “Foreman's main check runs on every main push, including documentation the suite reads”; “title filters, cancellation and release conditions retain their lifecycle guarantees”; “body workflow rejects each missing item and accepts bounded conforming bodies”; “Foreman's serial files exist and never overlap shared discovery”.
- `test/decide.test.ts`: “answer insertion preserves CRLF, unrelated answers, markers and reserves malformed decision IDs”.
- `test/diagnostic-seed.test.ts`: “seed metadata rejects unsupported versions, traversal, symlinks and changed manifests”.
- `test/disarm.test.ts`: “late conflict checks both running lanes and strict launch order without approval gates”; “late conflict refuses every unsafe candidate”.
- `test/freshness.test.ts`: “normalizes compared filenames, rename origins, and the 300-file cap”.
- `test/health.test.ts`: “release registration skips commits that cannot decide publication”; “release registration awaits publication while unrelated checks are present”; “release registration recognizes publication results and pending prerequisites”.
- `test/hold.test.ts`: “identified questions stay open and all other headings and CRLF bytes survive”.
- `test/init.test.ts`: “init --pr dry run shows exact generated files without PR calls”; “init --apply --pr commits only generated files and arms after read-back”; “setup PR differences include base, head, truncation and paths”; “apply uses migration writes, generates exact config, then is idempotent”; “mapping renames an assigned label in dry run and apply without creating its target”; “default-branch config is used without creating a checkout file”; “mapping control issue must agree with the effective config”.
- `test/issue-intake.test.ts`: “reconciliation reuses one marker issue and an existing link without destination edits”; “multiple or closed marker matches refuse creation and report every candidate”; “explicit reuse links the selected issue without adding a marker or changing fields”; “operation identities normalize repositories and distinguish source, destination and key”; “GitHub intake reads exhaust pages including PRs and resolve exact native dependencies”.
- `test/journal.test.ts`: “journal appends private JSONL beside the ledger and reports a corrupt line”; “readJournal validates lane entries but compares only plans”.
- `test/lane-boundary.test.ts`: “cleanup causes use error metadata and never child output or arbitrary messages”; “terminal lane clone cleanup previews, preserves work, and removes only clean published clones”; “clone cleanup counts a deleted worktree as removed”; “clone cleanup accepts or preserves a deleted worktree for each external, symlinked ancestor, locked, outside merged PR, unpublished, merged PR and missing HEAD state”.
- `test/lane-evidence.test.ts`: “branch fallback runs only with empty closing evidence”.
- `test/lane-identity.test.ts`: “lane config rejects root, misplaced keys, invalid ids and home”; “lane config accepts independent reviewer and broker accounts”; “lane config names invalid account fields and refuses shared users”.
- `test/lanes.test.ts`: “laneResult distinguishes running, missing, invalid and reported outcomes”.
- `test/launch.test.ts`: “launch derives role flags and reports Pair config errors in dry runs”; “allocation uses the maximum across tree, PR files and other ledger records, excluding own history”; “launch prompt requires a closing keyword for the lane's own issue”; “thread scan ignores malformed lines and finds first thread start”; “refused recorded launch leaves no journal”; “recorded dry-run launch creates no state directory or journal”; “launch command forwards the opt-in recording flag”; “launch refuses a reviewed queue entry removed during snapshot loading”; “lane prompts distinguish an absent pinned tool from unavailable version evidence”; “usage limit exit before thread startup is recorded from the final flushed transcript”; “automatic launch refuses exhausted or corrupt capacity while an explicit primary overrides it”; “automatic provider selection reaches the lane identity boundary”.
- `test/migrate.test.ts`: “dry run lists ordered steps and never calls the writer or node-id read”; “apply uses app writer in order, then re-run sees completed steps”; “control issue reuse, pin limit, existing-number and duplicate marker refusals”; “description table covers exactly the fixed-name vocabulary within GitHub's limit”; “foreman descriptions match the founder's 2026-10-07 texts”; “created label descriptions use case-insensitive names and raw argv strings”.
- `test/notices.test.ts`: “notice deduplication survives a fresh process and founder PR keys ignore the head”; “dry runs write nothing and delivered retention expires on a subsequent write”; “malformed and unsupported records fail closed without rewriting them”; “notice validation rejects non-scalar JSON fields instead of coercing them”.
- `test/notify.test.ts`: “stop dry run writes nothing; live stop signals all groups, clears pid and preserves the attempt”; “notify dry run and actual notification preserve attempts, role, allocations and thread”; “stopped Claude lane skips signals, uses its recorded session and resolves launcher model”; “notice cap is persisted at three; resume starts a new attempt and resets notices”; “spawn failure does not count a notice; thread change, early exit and hang return exit 1”; “notice prompt and CLI usage keep notification separate from recovery”.
- `test/outcome.test.ts`: “each lane outcome follows the evidence precedence”.
- `test/project-sync.test.ts`: “every derived state maps to a board status”; “Status options must have exactly one case-insensitive match each”.
- `test/prose-consistency.test.ts`: “refine prompt retains parser markers without pinning surrounding prose”.
- `test/reconcile.test.ts`: “missing or malformed reopening history emits no partial reconciliation”.
- `test/refine-next.test.ts`: “wake selection excludes tried candidates and respects occupied places and writes”.
- `test/refine.test.ts`: “apply re-reads, preserves CRLF and decisions, quotes strings, and writes body before labels”; “missing Choices made is inserted before Foreman with one new dated decision”; “insertions after a body without a final newline stay separate headings”.
- `test/relay.test.ts`: “registration validates the owner and argv before committing only to the current broker”; “recovery streams the missing prefix once and rebuilds a completed Claude report”; “broker registration uses the founder paths when its state environment is stripped”; “broker preserves fast-exit output when registration cannot read the harness owner”.
- `test/resume.test.ts`: “evidence resolves outcome and head time without modifying a dry run”; “raw resume view filters other repositories and rejects truncation”; “resume view maps head check rollup states”; “CLI success and refusal codes follow confirmation status”; “resume view falls back to an unlinked PR and accepts a matching result PR”.
- `test/route-capacity.test.ts`: “capacity reports every route even when primary is available and never writes marks”; “usage marks share routes across repositories, extend monotonically and prune expired marks”; “corrupt marks fail reads and make every route unavailable”; “capacity command accepts only a repository and reports unavailable state successfully”; “watch persists every exit and continues supervision when route marks are corrupt”; “credit exhaustion marks survive recovered credit and later dated writes”; “credit marks remain exhausted until a probe reports usable finite credits”.
- `test/run-check.test.ts`: “confirmed failure filing requires both confirming attempts' trusted publication and the current publication”; “filing uses the published confirming pair after an interrupted or unreported attempt”; “filing follows the confirming pair when a recipe budget is restored”.
- `test/run-diagnostic.test.ts`: “the isolation probe refuses a searchable directory even when listing is denied”; “a transfer budget result remains a timeout when the founder write fails”; “diagnostic outcome distinguishes incomplete execution from observed failures”.
- `test/run-pr-check.test.ts`: “backwards wall-clock steps complete a valid PR check on its first attempt”; “a clean exact head publishes command, configuration, environment and evidence identity”; “busy slots refuse without publishing and stale slots are reclaimed”; “watch starts lane heads once, holds refused jobs once, and cancels superseded owners”; “check output bounds dirty paths and output size”; “unavailable App credentials become a durable refusal instead of a respawning job”; “publishing stored local evidence stops automatic watch respawns”; “setup refusals replace interrupted and dead attempts while preserving publication identity”.
- `test/skill.test.ts`: “coordinator names availability and recovery markers without forwarding AFK”.
- `test/snapshot-format.test.ts`: “parser refuses malformed, unversioned, unsupported, and schema-invalid snapshots”.
- `test/sweep.test.ts`: “sweep records validate on read and write; duplicate ids are rejected”.
- `test/toolchain.test.ts`: “Node pins preserve declared versions and accept the first nonblank line”; “pnpm pins require exact versions and ignore integrity suffixes and other managers”; “pin reads use the chosen ref and fall back only when node-version is absent”; “missing tools and mismatches take precedence over unknown evidence”.
- `test/verify.test.ts`: “toLaneMerges filters foreign closing PRs and issues; fetch chunks issue aliases”; “toLaneMerges keeps more than twenty merge-commit checks”; “verify previews and records closed exited and handed-back lanes from their previous status”; “verify previews and records closed stopped lanes in the ledger and journal without cleanup”; “verify preserves inactive lanes with open or unknown issues and excluded closed statuses”; “verify merges exited lanes and preserves result-named merged lanes without abandonment”; “verify leaves open, unknown and running lanes alone and limits --pr to the named PR”; “verify keeps merged PR lanes out of abandonment, including result-named PRs”; “verification records clone cleanup done after removing a deleted worktree”.
- `test/watch-overdue.test.ts`: “overdue lanes include PR and active-command evidence at the p90 bound and exclude exited attempts”; “duration reference uses the latest twenty completed attempts started within thirty days”; “GitHub review submission evidence is bound to the head and the latest current request”; “status shares watch evidence and schemas distinguish live overdue lanes from exits”.
- `test/watch.test.ts`: “current-head check runs and legacy statuses drive exited-lane recovery”; “toWatchPoll counts completed Pair review checks over distinct heads and maps lane closing PRs”; “toWatchPoll maps only head checks and latest opinionated reviews on the head”; “watch persists a baseline, resolves a dead lane, and restarts without duplicate events”; “watch poll matches an unlinked merged PR by branch without changing link events”; “watch normalizes app and status issuers with run identities”; “watch poll reads merge state only for open PRs and tolerates older payloads”.

### test(critical-paths): cover health, command outputs and stale execution guards

#### What changed

Extend health failure states, validate live command results against their closed schemas, cover planner date and whole-file conflicts, reject stale lane-death replay across execution replacements, and check Pair rebase approval publication on the new head.

#### Why

Protect the critical-path behaviours identified by the test suite audit with direct assertions and mutation evidence, without changing production behaviour.

### feat(runner): report the 20 slowest tests

#### What changed

Each test-runner process appends up to 20 individual tests, ordered by descending duration, after the TAP output. Each TAP comment includes the duration in milliseconds, file and test name. Suites are excluded and embedded line breaks are escaped.

#### Why

Make new slow tests visible in Foreman, Pair and Workflow CI logs without adding a duration threshold or changing exit status.

### docs(pair): record concurrent-load timeout evidence

#### What changed

Recorded the coordinator's bounded diagnostic evidence for the four merge-plan and rebase cases reported in #806. No test, helper or production change is needed under the issue's D2 decision.

| Commit           | Test runner bound | Concurrent load                                              | Completed runs | Reproductions | Diagnostic run                         |
| ---------------- | ----------------- | ------------------------------------------------------------ | -------------- | ------------- | -------------------------------------- |
| `218616e` (head) | 120000 ms         | Foreman shared suite                                         | 10/10 passed   | 0/10          | `0e952931-e394-4e08-92c7-7ee2c5f796d6` |
| `df604d1` (base) | 10000 ms          | Foreman shared suite                                         | 10/10 passed   | 0/10          | `09ed8496-81e6-4cc1-9c02-e61ade3906b7` |
| `df604d1` (base) | 10000 ms          | Foreman shared suite plus busy loops at twice the core count | 10/10 passed   | 0/10          | `104c3709-caf8-4c96-9e60-e42602b9e0c1` |

All three diagnostics returned `not-observed`. Each used a 10-run, 60-minute bound. From `packages/pair`, the targeted command was `node --test --import ./test/hermetic.mjs --test-concurrency=3 test/pair-merge-plan.test.mjs test/pair-rebase.test.mjs`, through `scripts/test-runner.ts` at head, with `CI=true` and `pnpm test:foreman:shared` as concurrent load. The coordinator used these files because the planned full `pnpm test:pair` command encountered 20 unrelated macOS sandbox and private-home failures in the credential-free account; the four named cases passed in that run.

#### Why

The original failures returned `status: null` or empty stderr under other lanes' concurrent load. At the historical base, `reviewRun` bounded its synthetic `spawnSync` child at 10000 ms; killing that child can produce those symptoms. #823 (`e518ef4`) already replaced this test-side bound with `HANG_TIMEOUT_MS` (120000 ms). This mechanism fits the symptoms, but the diagnostics did not reproduce the original failure, including at base, so they do not establish its cause conclusively.

#### Decisions

Follow #806 D2's evidence-only branch: preserve the four cases' assertions, production timeouts and required checks. The coordinator ran the diagnostics under the founder's configured diagnostic account after D1 resolved the lane's missing configuration. No further reproduction runs are required. The original shared-machine load could not be recreated on demand; zero reproductions within these bounds does not prove absence of the intermittent defect.

## 0.140.1 — 2026-10-24

### test(freshness): inject retry sleep into live snapshot coverage

#### What changed

Run snapshot, file and comparison fetches in process with injected sleep and execution, preserving fault injection and outcome assertions. Share the mock program between in-process execution and CLI wiring cases. Keep CLI wiring cases and remove the temporary snapshot test timeout.

#### Why

Real retry backoff made this single test consume about 99 seconds of the shared suite.

## 0.140.0 — 2026-10-24

### refactor(tests): replace package prose pins with mechanical checks

#### What changed

Pair checks the packaged comment-check files and command token. Workflow checks delegation action names as whole tokens in standalone references and contracts. Embedded stage equality remains covered by the embedding check alone.

#### Why

Skill sentence edits should pass without weakening command, delegation-marker or helper behaviour coverage. Removed prose-only tests and duplicate embedded-copy assertions no longer pin wording.

### refactor(tests): fold repeated supervision and status cases into tables

#### What changed

Consolidate status alerts, handover CI variants and watch release outcomes into named tables. Keep documented human output, exact disarm payloads and legacy state loading coverage.

#### Why

Repeated setup and assertions made supervision changes expensive to maintain. Each folded case retains coverage through a shared assertion, with mutation samples checking that the retained tests still detect removed behaviour.

#### Decisions

Keep the handover main-health configuration test separate because it exercises `readHandover`, while the CI table exercises `deriveHandover`. Keep actual legacy baseline loading through watch startup; fold the old in-memory legacy suppression assertion into the legacy table rather than declaring it vacuous.

### refactor(tests): share planning and admission case tables

#### What changed

Share the launch, resume and notify lane-identity matrix and invalid startup-timeout rows. Move state-only planner cases into YAML fixtures, and fold queued admission holds, ledger occupancy, invalid configuration layers, write diagnostics and diagnostic seed permission cases into tables.

#### Why

Each behavior retains its decisive assertions while sharing setup, so new variants can be added without copying scripts. Process deadline and cancellation tests keep their existing synchronization and execution groups.

### feat(pair): enforce red-first commit history for executable changes

#### What changed

Pair merge planning refuses arming when required red evidence is missing, includes production paths or follows implementation commits. Unreadable evidence fails closed. The implement skill scopes red-first to bugs and executable critical paths, folds new cases into existing tables and removes superseded tests.

#### Why

Protect test-first evidence structurally without executing lane code or encouraging tests that pin prose. The obsolete pair-test-first prose assertions are deleted.

## 0.139.5 — 2026-10-24

### fix(test): terminate hung tests after a named timeout

#### What changed

Foreman shared and serial runs, Pair, Workflow and CI use a 120-second per-test timeout. After a reported timeout, a watchdog kills the test process group within one second and exits with failure. Measured slow tests have explicit larger limits.

#### Why

A test waiting forever with an active handle otherwise keeps the lane and CI waiting until their outer budget expires.

#### Decisions

Use Node's structured reporter events to detect timeouts while retaining TAP output, rather than matching diagnostic text. The CI workflow change requires the founder re-sign path.

### refactor(test): build expensive fixtures once per file

#### What changed

Release-history pagination and draft inventory faults use a small signed repository and injected publisher commands instead of rebuilding the distribution. Doctor setups share one lazily generated PEM string and write separate private key files.

#### Why

Avoid a second full release build and repeated RSA generation while retaining every existing case and assertion.

### refactor(test): exercise reporting commands in process

#### What changed

Activity, activity report, journal and lanes tests call the existing command entry points in process. CLI children remain for process exit and output wiring and the checks that external tools are not invoked.

#### Why

Repeated command graph loading dominated these reporting tests. Keep the reporting assertions while avoiding a CLI process for each argument, policy and state variant.

### refactor(test): exercise context, authority and resume commands in process

#### What changed

Run context, authority and resume input variants through their exported command entries. Retain one CLI process per output, error, stdin or lane configuration mechanism.

#### Why

Reduce competing CLI processes in the shared test pool while preserving the existing behavioural assertions and CLI boundary coverage.

### refactor(test): use declared git state for verify decisions

#### What changed

Run verification decision cases against a state-backed fake of the existing git seam. Keep real git for worktree, branch, status, object and fast-forward effects, and retain all existing outcome assertions. Cover dry-run cleanup with both fixtures.

#### Why

Repeated repository setup and git queries dominated verification tests. Decision cases need declared repository state while integration cases still exercise git and the filesystem.

#### Decisions

Share ledger and GitHub fixture data across both modes. Parse git arguments into typed queries, preserve git's output formats and reject unsupported queries. Assert fake cleanup against state instead of disk.

### refactor(pair): run host-independent config cases once

#### What changed

Run shared configuration and standalone-package cases once on the canonical runner. Keep the publication matrix and repeated reviews on Codex, with one Claude review covering its result envelope and explicit reviewer model. Retain the schema layer matrix.

#### Why

Both host names resolve to the same configuration CLI. Removing duplicate pipelines preserves configuration coverage while shortening the suite.

### refactor(tests): remove redundant sleep-based ledger lock checks

#### What changed

Remove the two launch contender tests, queued snapshot contender test, slow budget goal contender loop and slow process stop contender test. Retain the deterministic lock probes, launch gathering lock-file check and all other coverage unchanged.

#### Why

The removed tests raced 300 ms sleeps against 100 ms ledger lock deadlines and could fail correct changes under machine load. Existing deterministic checks detect reads and process signals under the ledger lock without that timing dependency.

### fix(tests): wait for a positive GitHub abort child pid

#### What changed

The watch-poll abort test waits for a positive integer pid before aborting its fake GitHub child. Its fake child first writes an empty marker and delays the pid write to exercise the incomplete-marker window.

#### Why

Reading the marker between creation and content publication previously accepted pid 0, making an otherwise successful transport abort check fail.

#### Decisions

Keep the existing 200-attempt budget, failure message and shared fake helper. Empty, invalid and non-positive marker values continue waiting; production transport behavior is unchanged.

### refactor(pair): coordinate worker tests with barriers

#### What changed

Replace detached-worker delays with shared entered/release file barriers and bounded state polls. Split reviewers wait for every expected role to start. The refused-check test holds its fetch rejection until the listener reopens. Test cleanup releases holds before removing fixtures.

Use a shared 120-second hang detector for synchronous and asynchronous review commands, including the delegated lane helper that waits for a review.

#### Why

Fixed delays race worker startup and completion on loaded machines. The former ten-second review bound could kill a valid slow test run.

### chore(tests): remove tests without behavioural coverage

#### What changed

Delete seven redundant or prose-only test files and the unused lesson fixtures. Move the shared skill readers unchanged into test support. Preserve investigation packaging and command consistency checks in the skills tests and two watch cases in the watch tests.

#### Why

Keep the suite focused on shipped behaviour and mechanical consistency rather than wording, configuration or fixtures that only test themselves.

#### Decisions

The stalled-review and overdue-lane behaviours already have coverage in the watch and overdue suites. Retain the non-required-workflow and disarm reason/owner cases in the owning watch suite. Host install tests already exercise both hosts, replacement, rollback and installed Pair configuration. Status tests cover `holds_release`.

Drop the format-command case: the existing script checks cover CI selection or hermetic preloads, and there is no owning formatting/tooling test beyond the deleted file. Lint and format continue to exercise repository configuration.

### refactor(tests): replace Foreman prose pins with mechanical checks

#### What changed

Remove sentence assertions from Foreman skill, refine, lane, recovery and documentation tests. Check named schema fields, result parser keys and outcomes, refine markers, command names and flags instead; retain links, composition, dry-run pairing and Pair principles synchronization.

#### Why

Prose edits should not require test changes; names consumed by code must stay valid.

#### Decisions

The refine brief template is excluded: it does not contain the instruction markers, and changing it would alter runtime behaviour. Export the existing draft-gap vocabulary without changing parsing behaviour.

The final enumeration also removes remaining sentence pins from coordinator authority/recovery, Bug-reuse, diagnostic, planner, notification, CLI-documentation and activity-report tests. Named items and their existing runtime tests stay.

### docs(test): define critical paths and testing rules

#### What changed

AGENTS.md now names critical paths and rules for choosing tests, boundaries, assertions and deterministic seams. A linked and indexed testing guide explains the patterns to reuse. The enforcer rule explicitly excludes tests matching a rule's wording.

#### Why

Refinement and Pair review need the same testing policy so changes protect observable behaviour without adding prose pins or unnecessary process tests.

### fix(pair): finish background review before test fixture cleanup

#### What changed

The start-lock contention test waits for its detached review job to finish before deleting the synthetic repository. A delayed synthetic reviewer verifies that the test cannot return while that job is still running.

#### Why

Main CI run 40026638883 failed with ENOTEMPTY in this test's fixture cleanup. The test returned after the background start, while the worker was still writing files inside the directory being removed.

### fix(test): record hung GitHub child identity before Node startup

#### What changed

Hung GitHub transport fakes record their PID in a shell wrapper before replacing that process with Node. Deadline tests cover both immediate and delayed Node marker initialization, for reads and writes.

#### Why

Under CI load, the transport deadline could kill Node before it wrote the PID marker. Reading that missing marker failed instead of checking that the deadline killed the child.

#### Decisions

Keep the one-second deadline, timeout classification and child-death assertions. The wrapper uses exec so the recorded PID remains the transport child PID. Production transport behaviour is unchanged.

### fix(tests): gate GitHub deadline tests on child readiness

#### What changed

The hung read and write cases stay in the shared pool and use a controlled startup gate and mock clock, allowing the PID marker to become ready before advancing the injectable deadline. Await the actual child exit and retain the timeout and dead-child assertions.

#### Why

Main run 40056839582 failed because the one-second deadline could kill the fake GitHub child before even its shell wrapper wrote the PID marker. A deterministic delayed-startup reproduction covers both reads and writes without real sleeps or load assumptions.

#### Decisions

Observe the transport's real child through a pass-through spy on Node's execFile; transport spawning, stdin and cancellation remain exercised unchanged. The mock clock advances a 60-second test policy deadline without waiting in real time, adding no fixed wall-clock delay. Production code and deadlines stay unchanged. Remove the superseded shell-wrapper helper and bounded liveness polling.

## 0.139.4 — 2026-10-23

### fix(diagnostic): measure durations with a monotonic clock

#### What changed

Diagnostic step and run durations use a monotonic clock and round to integer milliseconds, including refused runs. PR checks persist valid durations when the wall clock steps backwards and complete without spending another attempt.

#### Why

Wall-clock subtraction could produce negative durations and cause PR checks to reject their own records after publication began.

#### Decisions

Keep wall-clock starts for cross-process progress and existing budget arithmetic. Keep the record schema, negative-duration validation and already-clamped sweep durations unchanged.

### refactor(test): exercise production guards instead of test-local logic

#### What changed

Watch attention tests drive repeated production polls and inspect durable event records. Concurrent launch tests synchronize unlocked admission and keep the first process live so the locked slot check decides admission. Verify, ledger and authority cases assert the specific policy or refusal they name. Resume retains its existing missing-correction coverage and narrows the CLI argument case to the errors it reaches.

The unused non-head-only health policy mode is removed; health fixtures now exercise production release semantics.

#### Why

The audit found tests that passed while production guards could be removed. Scratch mutations demonstrate that these cases detect broken production behaviour, while the release characterization suite preserves existing behaviour.

#### Decisions

Use existing launch dependency hooks to synchronize gathering, with request-specific goals and the test process as a live process identity. No new production injection point is needed.

## 0.139.3 — 2026-10-23

### fix(tests): keep activity and readiness fixtures current

#### What changed

Activity report and authority readiness fixtures use the current time, with matching report filenames and proposal ids. Activity timestamps align with the report filename’s second precision for interval boundary assertions.

#### Why

CLI children read the real clock. Fixed fixture dates eventually put activity outside the report window and expire authority grants, causing otherwise healthy checks to fail.

### fix(lanes): recognize Linux Node 26 lane processes

#### What changed

Resolve Linux `node-MainThread` command names through the existing process executable fallback, alongside Node 24's `MainThread`. Node-launched lanes can be verified for notify and stop again. Other command names and failure handling stay unchanged.

#### Why

Node 26 changed its Linux main thread name, causing the exact-name check to leave a running lane's identity uncertain.

### fix(test): await rejection assertions and enforce them in lint

#### What changed

Await the three floating rejection assertions and match each invalid hold argument to its expected error. Code lint now rejects standalone calls to `assert.rejects` and `assert.doesNotReject`.

#### Why

Rejection assertions must settle within their tests and check the intended failure reason.

#### Decisions

Run a local Oxlint JavaScript plugin in a separate lint pass, so formatting still enables only its spacing rule.

## 0.139.2 — 2026-10-23

### docs(design): record the container lane backend investigation

#### What changed

Adds `docs/design/0004-container-lane-backend.md`, indexed from `docs/README.md`. The record describes a candidate container shape for llm-box lanes, inventories every foreman module that assumes a shared kernel with the change it would need, compares the container boundary with the current account boundary, and gives a recommendation, a rough size and a founder-run spike plan for #784.

#### Why

The founder asked whether containers would replace the sudo-based lane boundary with a cleaner one on llm-box (#781). The spike and the proceed/stop decision moved to #784, so this change records the design basis the founder and the spike start from. Nothing here implements or changes the current boundary.

#### Decisions

Recommendation: **proceed for llm-box only**, conditional on the #784 spike; keep the macOS account boundary on the founder's Mac and keep the reviewer and broker outside the lane container. The broker keeps its request kinds, allowlist, fixed permissions and usage log; only caller authentication changes because `SUDO_USER` has no cross-container meaning. Two starting assumptions in the issue were corrected from the code at `a809b73`: the macOS guards are not in `src/doctor/doctor.ts`, and the diagnostic identity is also pinned to `/Users/<user>`.

### fix(pair): start served requests in the reviewer home

#### What changed

Pair `serve` enters the serving account’s home before authenticating or cloning. Broker, git and subsequent commands run from that home or its repository checkout, including the first review for a repository.

#### Why

A forwarded lane directory may be unreadable to the reviewer account. Inheriting it prevented git from completing the first clone and stopped the delegated review before it started.

## 0.139.1 — 2026-10-23

### docs(isolation): explain lane, reviewer and broker boundaries

#### What changed

Add an isolation guide with account and review diagrams, credential inventory, required GitHub settings, compromised-lane capabilities, residual risks and doctor coverage. Record the accepted design and rejected alternatives in design record 0003. Link both from the documentation index and connect the guide to architecture and setup.

#### Why

Readers need to understand the trust boundaries before following setup, and the founder's isolation decisions need a durable rationale separate from the incident history.

### fix(pair): restore read preapprovals for served Claude reviewers

#### What changed

Served Claude reviewers explicitly preapprove reads and searches in the review checkout and read-only Git inspection. Verifiers also preapprove their candidate file. Git output writes are denied. Both host READMEs describe the reviewer account's read boundary.

#### Why

The credential subprocess scrub forces Claude Code from plan mode to default mode, leaving candidate-file reads without approval and degrading delegated reviews. Direct reviews retain their existing flags.

#### Decisions

Per #791 D1, file access follows the reviewer OS account's permissions. The preapprovals supplement Claude Code's built-in read-only access; they do not confine filesystem reads. The credential scrub remains enabled.

## 0.139.0 — 2026-10-23

### feat(doctor): report reviewer and broker isolation

#### What changed

Doctor reports nine named checks for secrets, sudo, helpers, token scope and GitHub runner/workflow settings. Broker-configured lane credential checks use founder installation reads instead of the lane key. Pair serve supports a read-only account/version ping. Setup documents the account boundary and readable inventory.

#### Why

OS and organization settings can drift independently of Foreman, so missing protections must be visible without changing them. Installations without reviewer or broker configuration keep their existing readiness.

#### Decisions

With a broker configured, retain existing lane credential assertions using the founder's organization installation read, as decided in #779 D2. Legacy JWT probes remain for identities without a broker.

### docs(agents): run the full check once per PR

#### What changed

AGENTS.md "Changes and checks" now tells lanes to run `pnpm format`, `pnpm lint:code` and the full `pnpm check` before the first push of a PR. Later pushes on the same PR run `pnpm format`, `pnpm lint:code`, `pnpm typecheck` and only the test files covering the changed modules plus any test that failed earlier, with the command form for selecting test files. The full `pnpm check` runs again only when the change touches a named shared seam, changes an exported signature used outside its module, or a rebase brought in other changes to the same files.

#### Why

Lanes ran the full `pnpm check` on every push, so each review round cost about ten minutes of tests even when the fix touched one module. The `check` on `main` still runs after every merge and remains the backstop.

## 0.138.0 — 2026-10-23

### feat(lanes): configure delegated reviewer accounts and pin review issuer

#### What changed

Lane identity accepts optional reviewer and broker accounts with field-specific validation. Every launcher path carries configured reviewer forwarding settings. The boundary no longer copies the reviewer OAuth token from model-env.json into a lane. CI profile diagnosis and doctor enforce the configured reviewer App id for the required Pair review check where the repository requires review. Configuration explanation preserves other groups on invalid identity, and sweep reports a refusal before recording a dispatch.

#### Why

Review credentials belong outside the implementer account, and required review checks must come from the intended reviewer App.

## 0.137.2 — 2026-10-23

### fix(pair): refuse reviews served by a mismatched model

#### What changed

Record the reviewer provider and credential source in results, status and job accounting. Include non-Anthropic providers in review attribution. Fail the Pair review check before posting when reported models do not match the configured reviewer model, retaining the served identity in the failed job.

#### Why

A routed backend could serve a different model while Pair attributed and approved the review as the configured model.

## 0.137.1 — 2026-10-23

### fix(lanes): redact loaded credentials from relayed output

#### What changed

Live and recovery relays redact loaded credential values and GitHub installation tokens from founder-side transcripts, reports and results. Recovery offsets count redacted bytes and private lane files stay intact.

#### Why

A failing harness assertion could expose model credentials in stored founder-side output.

#### Decisions

Match loaded strings of at least eight characters and their JSON-escaped forms, longest first. Redact complete lines before frame splitting and replay from byte zero to resume the redacted stream without a new persisted offset format.

## 0.137.0 — 2026-10-23

### feat(pair): run the review lifecycle in a delegated reviewer account

#### What changed

Pair gains `serve`, which reads one JSON request on stdin and runs one of `review`, `wait`, `status`, `result`, `respond`, `discuss` and `cancel` against the serving account's own clone. Serve takes every setting from the serving user's config only, builds each backend's environment itself with the Claude credential from the broker and `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1`, and gets reviewer App tokens from the broker instead of a PEM. Each served request appends a line to a usage log. With `reviewer_runner` and `reviewer_user` set in the user config or launcher config, the lane's seven commands forward through `sudo -n -u <reviewer_user> <reviewer_runner>` and print the same output and exit status. The config schema gains `reviewer_runner`, `reviewer_user`, `broker_runner` and `broker_user`.

#### Why

A lane on a fallback route could not authenticate the reviewer, and a lane could edit its launcher file or `.pair.json` to change which model reviewed its own work. The reviewer now runs as another account that the lane can only trigger through one fixed command (#771 D3).

#### Decisions

Serve ignores the launcher's `implementer_attribution: off`, because every setting comes from the serving user's config. The request's optional `workspace` keys state so lanes that share a repository keep separate jobs.

## 0.136.0 — 2026-10-23

### feat(broker): mint scoped lane and reviewer tokens from a credential broker

#### What changed

Adds the `foreman credential-broker` command. It reads one JSON request from
stdin and answers `lane-token`, `reviewer-token`, `reviewer-credential` or
`ping` for the caller named by `SUDO_USER`. Lane tokens are limited to one
allowlisted repository and the configured permission set; reviewer tokens are
limited to one repository with `pull_requests` and `checks` write plus
`contents` and `issues` read. The command refuses unknown kinds, malformed or
unlisted repositories and disallowed callers before reading a key or calling
GitHub, validates the configuration and secret files, and appends a usage log
line per request.

`mintInstallationToken` accepts an optional scope so the token request carries
`repositories` and `permissions`; existing callers keep the unscoped request.

`docs/commands.md` documents the command and protocol. `docs/setup.md` gains
the broker account, sudoers rules, fixed helper, `broker.json` and the lane
`gh` and Git credential helpers that request tokens from the broker.

#### Why

A lane that holds the lanes App key can write to every repository in the
installation, and Pair reading the reviewer key from the same home lets a
hijacked lane post as the reviewer. Moving both keys and the reviewer
credential into an account that runs no model bounds each lane token to one
repository and the fixed permission set.

## 0.135.2 — 2026-10-22

### ci: run pull request checks from the default branch workflow

#### What changed

`pr-title.yml`, `pr-body.yml` and the ci-profile title and body templates trigger on `pull_request_target` instead of `pull_request`. The drift rule for the two PR checks now requires `pull_request_target` with `edited` and `synchronize` and reports a `pull_request` trigger as workflow drift. A test checks that the generated and live PR check workflows never reference the PR head or a checkout ref.

#### Why

A `pull_request` run executes the workflow file from the PR branch, so a lane could rewrite the job or route it onto the self-hosted `llm-box` runners (#771). `pull_request_target` runs the default branch's file while still reporting the check on the PR head, which keeps the checks on `CI_RUNS_ON` and lets the founder restrict the runner group to default-branch workflows.

#### Decisions

The checks stay on llm-box rather than moving to hosted runners (#771 D4). `pr-title.yml` is hand-managed since #662 and is edited directly; `pr-body.yml` is regenerated so its ci-profile marker stays valid. The checkout in the title job stays, because under `pull_request_target` it fetches the base branch, so the script that validates a title is always the merged one.

## 0.135.1 — 2026-10-22

### chore(ci): pin Node 26.12.1

#### What changed

Foreman pins Node 26.12.1. CI installs it through `.node-version`, and doctor and the setup docs name it.

#### Why

Node 26.12.1 is the October 2026 security release. It fixes high-severity Brotli, TLS hostname and DNS vulnerabilities in 26.12.0.

## 0.135.0 — 2026-10-22

### feat(issue-write): append decisions and questions to closed issues

#### What changed

Body-only decision appends and questions with an existing decision gate work on
closed issues, including dry runs and identical retries. Accompanying metadata
edits still refuse, and revision and read-back protections remain in place.

#### Why

The coordinator must be able to record the outcome of a founder step after that
step closes an issue, without reopening it or changing its labels or relations.

### fix(verify): classify release from the repository's release source

#### What changed

`foreman verify` now derives the repository's release source with the same detector `foreman status` and `foreman reconcile` use. A release check detected from the default branch's workflows is classified instead of leaving `release` as `not configured`. A repository with an explicit `release` key keeps its current behaviour. When the workflow read fails, verify leaves `release` as `not configured` and adds a `release source unknown` notice carrying the read error.

#### Why

Verify built its health policy without a release source, while reconcile passed the status release source. A failing workflow-detected release was therefore invisible to the post-merge check on repositories that declare no explicit `release` key.

## 0.134.0 — 2026-10-21

### feat(lanes): classify exhausted OpenRouter key credits

#### What changed

Recognise the observed key-limit refusal as `credits_exhausted`, exempt it from the automatic attempt budget, and mark its route exhausted without a reset time until a credit probe reports usable credit. Resume refuses this kind and directs a fresh attempt through plan and launch. Command schemas, CLI documentation and the coordinator recovery guidance describe the new kind.

#### Why

A spent OpenRouter key limit ends Claude Code with a host refusal. Recording that refusal keeps automatic attempts available for implementation and avoids selecting an exhausted route.

#### Decisions

Match only the observed case-sensitive substring `Key limit exceeded`, including Claude's final error result. Empty-account HTTP 402 text remains unobserved and has no matcher. Null marks remain on disk after credit returns; fresh credit probes determine availability without changing writer inputs.

### chore(lanes): declare the deepseek-flash implementer fallback

#### What changed

`.github/foreman.yml` declares the `deepseek-flash` implementer fallback route (OpenRouter, Claude Code harness, preset `deepseek-only`) under `implementer.fallbacks`. No other key changes.

#### Why

Route selection and `foreman launch --route deepseek-flash` found only the primary route in this repository, so the OpenRouter fallback built in M13 could not be used when the primary route has no capacity.

#### Decisions

The founder chose the values on 2026-10-21: effort medium, minimum credits 2 USD, 1M context window, compaction at 400k tokens, 64k output tokens. The model is the OpenRouter preset `deepseek-only`, which pins the provider.

## 0.133.0 — 2026-10-21

### feat(alert): notify the founder when implementer capacity runs out

#### What changed

Added `foreman alert` with private Telegram configuration, a single timed request, safe failure output and persistent per-repository deduplication across Telegram and host push. `--check` reads keys without Telegram configuration; `--delivered push` acknowledges host delivery without a request. Capacity-refusal guidance uses host push when delivered and Telegram otherwise, while continuing lane and PR supervision. Simulated scenarios enforce the launch hold, alert flow and suppression on a later wake. Usage-limit recovery defers to capacity alert handling instead of escalating the outage.

#### Why

An away-from-keyboard founder needs a durable notification when implementer routes have no capacity.

## 0.132.0 — 2026-10-21

### feat(lanes): relaunch usage-limited attempts on available routes

#### What changed

Usage-limit attempts refuse resume and direct the coordinator through plan and launch. A safe continuation of one same-repository closing PR whose branch names the issue reuses its slot, branch, PR and sequential allocations. Missing PR-origin evidence keeps the issue in review. A simulated scenario grades recovery without founder intervention or route overrides.

#### Why

A fresh attempt can use the route selected by capacity while preserving work that cannot safely move between provider sessions.

#### Decisions

Continuation maps retain issue-to-PR entries and carry an auxiliary attempts map so derived state can name the recorded attempt without reading the ledger.

## 0.131.0 — 2026-10-21

### feat(lanes): select implementer routes by capacity

#### What changed

Usage-limit exits record machine-wide route exhaustion through the reset. Launch, queued launch and live plan select primary then declared fallbacks with enough OpenRouter key credit. Explicit routes override automatic selection. The read-only capacity command reports all routes, balances and reasons.

#### Why

New work can use a funded fallback while the subscription is exhausted and return to primary automatically after reset.

#### Decisions

Marks are locked separately from the ledger and only extend exhaustion; repeated exit handling converges. Failed credit probes and corrupt marks block automatic selection. Mark-write failures are reported while lane exits and host failures still persist. Unlimited key credit is unavailable. Resume and notify retain their recorded routes.

## 0.130.0 — 2026-10-21

### feat(lanes): declare fallback context and output limits

#### What changed

Claude fallback routes accept optional context window, compaction window and output token limits. Schema validation enforces their ranges, and routed lanes receive the matching environment variables. Pair removes the overrides for reviewers and verifiers.

#### Why

Opaque provider models otherwise use Claude Code’s default limits and compact earlier than their declared capacity requires.

## 0.129.0 — 2026-10-21

### feat(lanes): run Claude implementers on explicit OpenRouter routes

#### What changed

Launch accepts a declared Claude fallback route. The ledger retains the route for resume and notify; admission and dry runs check the key without exposing it. The lane boundary supplies provider credentials only to routed lanes. Pair records the provider, attributes the routed model and removes route overrides from reviewer and verifier environments.

#### Why

Manual fallback routing lets lanes use OpenRouter while reviewers retain their own models and subscription login.

#### Decisions

Use the spike's preset verbatim, preserve the recorded model across restarts, and keep automatic selection and queued route requests for later work.

## 0.128.0 — 2026-10-21

### fix(lanes): preserve attempts on Codex usage limits

#### What changed

Record terminal Codex usage limits as `usage_limit` host failures, preserving the automatic attempt budget. Parse and persist an optional reset time in the local host zone, expose it in lane and resume evidence, and refuse automatic resume until it passes or the founder overrides the gate. The coordinator reports the limit once and parks the lane.

#### Why

Account usage limits are host outages. Retrying immediately spends effort without restoring the account and must not consume issue retries.

### feat(config): declare implementer fallback routes

#### What changed

Contract version 2 accepts ordered OpenRouter fallback declarations with explicit harnesses, models, optional effort and minimum credits. Schema validation rejects malformed entries; lint reports each repeated route name once.

#### Why

Later route selection and capacity work need one validated configuration shape. Configurations without fallbacks retain their existing parsed shape and launch behavior.

## 0.127.1 — 2026-10-21

### fix(entry): read Claude skill routes by path

#### What changed

The entry reads a skill route's returned path and follows its workflow. Claude uses the Skill tool only for plugin routes. The routes reference clarifies that `invoke` is a founder-facing spelling.

A scripted Claude coordinate scenario and entry grader reject Skill tool calls for skill routes and require a successful path read before handoff.

#### Why

Claude refuses model invocation of explicit-only skills, so starting the coordinator through the Skill tool stopped the entry handoff.

#### Decisions

Keep explicit-only rendering and direct coordinator invocation unchanged. Simulated evidence verifies guidance and grading, not live model adherence.

## 0.127.0 — 2026-10-21

### feat(diagnostic): detect missing seeds and prepare configured repositories

#### What changed

Doctor reports pnpm seed readiness at the default branch head. Status alerts on missing completed seeds. Founder-owned diagnostic configuration can list repository checkouts, and `prepare-diagnostic-seed --all` previews or explicitly applies preparation for that list.

#### Why

Dependency and toolchain changes can leave diagnostics and local checks without usable seeds. Detection exposes the gap before an investigation is blocked, and batch preparation lets the founder keep managed repositories current in one invocation.

#### Decisions

Detection shares key computation and structural seed validation across command surfaces and reads only committed objects and seed inventories. Unknown conditions remain doctor diagnostics. Preparation stays founder-run, with no watch event, notification or ledger state.

### fix(entry): hand off fully translated coordinate requests directly

#### What changed

Fully translated coordinate requests hand off without a founder question and report their exact forwarded arguments. Several named issues become repeated issue selectors. Leftover prose still requires one confirmation, and missing scope still asks before handoff. Scenario graders enforce direct handoff, stated flags and qualifier confirmation.

#### Why

The entry asked founders to confirm requests it had already translated completely, interrupting unattended coordination.

## 0.126.3 — 2026-10-21

### refactor(entry): use catalogue target and status fields

#### What changed

The entry reads target requirements from the selected route and chooses status commands from its returned invocation list. It retains repo-only intake, checkout mismatch handling, status argument shapes and sandbox-safe evidence reads.

#### Why

Repeating the catalogue in the prompt lets routing guidance drift from the CLI. Keeping the catalogue as the source reduces duplicated instructions while preserving routing behaviour.

## 0.126.2 — 2026-10-21

### fix(refiner): accept explicit effort with haiku

#### What changed

Haiku refinement drafters accept low, medium, high, xhigh and max effort in coordinator.json. Context resolves the preference and doctor reports it as valid. Invalid efforts retain the existing repair guidance.

#### Why

The Haiku-specific refusal prevented the founder from choosing an explicit refinement effort.

## 0.126.1 — 2026-10-21

### refactor(cli): declare failure prefixes beside command handlers

#### What changed

Command modules declare their runtime failure prefixes. The CLI formats failures without a command prefix table, and commands create classified usage errors through one shared helper.

#### Why

Keep failure classification and diagnostics consistent as commands are added, preserving existing stderr text, exit statuses and JSON runtime failures. All registered commands are checked for stderr-only JSON usage failures.

## 0.126.0 — 2026-10-21

### feat(checks): enforce post-merge filing rules

#### What changed

Run-check refuses commits other than the issue's latest closing PR merge before recovery or an attempt. Confirmed failures report filing permission after publication, requiring trusted App comments for the two confirming failed attempts in the current recipe budget and a successful current publication. The command schema, CLI reference and coordinator guidance describe the gate.

#### Why

The coordinator needs deterministic commit and publication checks before filing a confirmed failure. Admission-stop disarming and regression severity remain coordinator judgement.

### fix(issue-write): guard whole-body amendments against stale revisions

#### What changed

Whole-body edits read the current issue, accept an optional expected body revision, re-read before writing and verify the written body. Dry runs report the revision for a later live call. Closed issues and stale revisions refuse without writing.

#### Why

Concurrent amendments could silently overwrite another body change. The read guard narrows the race window and read-back detects a differing result; GitHub issue PATCH has no compare-and-swap.

## 0.125.1 — 2026-10-21

### fix(entry): resolve coordinate scope before confirmation

#### What changed

Exact route spellings no longer remain as unconsumed requests after flags are extracted. Coordinate entry translates founder-stated plain language scope and availability and confirms the exact handoff arguments once. Missing scope asks for scope before handoff.

#### Why

Resolved requests were prompting for confirmation of raw text without their intended selectors or availability. Parser tests and synthetic scenario graders enforce the entry boundaries.

## 0.125.0 — 2026-10-21

### feat(eval): compare skill revisions with blinded scenario runs

#### What changed

Add checkout-only `foreman eval` with a default dry run, spend refusal, blind labels, host-observed evidence and a different-family judge. Persist synthetic reports outside git and allow lessons to cite eval cases under the existing acceptance checks.

#### Why

Skill changes need comparable behavioral evidence before merge, with explicit limits on model spend.

#### Decisions

Reuse the scenario live harness and retain deterministic grades alongside judge scores. Refuse skill/case combinations the harness cannot exercise, preserving specialist handoff stubs. Keep incomplete reports and conservative spend accounting after host or judge failures. Claude receives a dollar budget; unknown Codex costs count at the ceiling with bounded turn time.

## 0.124.0 — 2026-10-21

### feat(watch): report overdue live lanes and stalled reviews

#### What changed

Watch reports live attempts at a configured multiple of recent completed-attempt p90 and armed PRs waiting on current-head changes requested. Status shares the same evidence and distinguishes live work from exited lanes. Durable fingerprints suppress unchanged conditions across polls and restarts.

#### Why

A live process alone did not explain unusually long work or review requests waiting for a new commit. These report-only signals give the coordinator age, reference and owner evidence without spending attempts or stopping work.

#### Decisions

Duration history uses the latest twenty completed attempts started within thirty days, with at least four samples. Review age uses the latest head-matching changes-requested submission timestamp from GitHub. Existing saved polls without a timestamp remain readable and supply no stalled-review signal.

## 0.123.1 — 2026-10-21

### fix(refine): accept longer usage sketch closing fences

#### What changed

Architecture Usage sketches accept closing fences with at least as many matching
backticks or tildes as the opener. Shorter fences, different markers and trailing
text still leave a sketch unclosed.

#### Why

A valid sketch closed by a longer fence was incorrectly reported as an
`architecture-usage` structural gap during refine apply and its dry run.

## 0.123.0 — 2026-10-21

### feat(coordinator): supervise an already-running watch by heartbeat

#### What changed

Route an already-running watch refusal through the status heartbeat. A poll within 10 minutes keeps supervision on the existing watch; a stale or missing heartbeat is reported once for founder action without a start retry. The refusal leaves the AFK re-arm allowance intact, and the coordinator never stops or kills the recorded watch pid.

#### Why

A refused second start can leave a healthy watch running. Treating that refusal as a startup failure needlessly stalls supervision.

## 0.122.2 — 2026-10-21

### feat(scenarios): grade coordinator watch-event command sequences

#### What changed

Added 18 simulated watch-event scenarios, command-sequence graders, coverage reporting and an event-row mutation regression. Reduced coordinator phrase tests to structural and safety checks, with explicit dispositions for prose-only coverage.

#### Why

Coordinator prompt changes need evidence of command order and safety boundaries. Phrase assertions alone pin wording without demonstrating behaviour.

#### Decisions

Keep live evaluation manual. Synthetic GraphQL-backed reads grade command attempts, and the scripted scenarios do not establish real-model adherence.

### fix(reconcile): preserve issues reopened after a verified merge

#### What changed

Reconciliation reads the latest GitHub reopening event and suppresses issue closure when it follows the matched merge. Issues left open after verification still receive their owed closure, including when an earlier reopening preceded the merge. Missing or malformed reopening evidence fails the read.

#### Why

A verified lane's old merge evidence previously closed reopened work again on each coordinator wake, preventing renewed admission.

#### Decisions

Keep reopening history in GitHub and pass an optional map through reconciliation. Only closure uses the new comparison; verification and judgement retain their existing rules.

## 0.122.1 — 2026-10-21

### fix(lanes): use shared liveness in close guards and occupancy

#### What changed

Issue and PR close guards and late-conflict disarm use the shared process identity projection. Journal occupancy, activity and activity reports count observed exits as unknown when their end time has not been recorded.

#### Why

Stale running ledger rows should not block closure or count as live attempts after their processes exit or their pids are reused. Reads leave the ledger and history unchanged.

## 0.122.0 — 2026-10-21

### feat(skills): render explicit coordinator workflows per host

#### What changed

Render Foreman skills at install time into separate Claude and Codex trees, with explicit invocation metadata and content-based staleness reports. Preserve operator-owned skill entries and migrate package and canonical links to their host's rendered tree.

Consolidate coordinator guidance around named anchors. Validate each rendered skill for repeated prohibition sentences, positional references and broken local anchors. Retire closed pending enforcer references and make Codex entry discovery reflect explicit-only skills.

#### Why

A coordinator should read one specification of judgement over CLI results with its host's syntax. Separate renders remove host branches from prompts and prevent specialists from bypassing deliberate entry selection.

#### Decisions

Keep the source skill directories in the package. Render and compare in memory for dry runs; publish changed trees through sibling staging directories. The coordinator permits read-only `gh api` calls, and model-written body edits retain previews at their owning durable-writes anchor.

## 0.121.0 — 2026-10-21

### feat(ci): generate structured PR body checks

#### What changed

Opt-in `ci.body_check` generates a checkout-free `PR body` workflow that checks four exact headings, a 60-line bound and `Closes #N`. CI profile generation and drift track it, and Pair's PR instructions produce the same shape. Foreman enables the check itself.

#### Why

A predictable PR body gives reviewers the reason, change, scope and verification in the same places. The check reports structural failures without grading content or adding a required merge gate.

## 0.120.1 — 2026-10-21

### fix(diagnostic): keep pnpm seed keys stable across releases

#### What changed

Root and workspace manifest hashes include only the documented dependency fields, so release versions, other metadata, whitespace and top-level field order can reuse a prepared pnpm seed. Dependency material and toolchain changes still select a new key. Raw committed files remain the inputs to validation and preparation.

#### Why

Release automation changed the seed key on every version bump, making the founder repeatedly prepare otherwise identical package material.

#### Decisions

Seed identity format 3 distinguishes normalized manifest hashes. Existing seeds remain on disk and need preparation once under the new format; the inventory manifest remains version 2.

## 0.120.0 — 2026-10-21

### fix(tests): isolate real-process tests from shared suite load

#### What changed

Foreman's real-process and lock-sensitive test files run one at a time after the shared suite locally. CI waits for every shared Foreman, Pair and Workflow suite before starting the same serial group. CI workflow runs queue together so files from another push or dispatch cannot overlap the serial group. Shared files retain glob discovery, and a structural check verifies that the groups cover every file exactly once and that serial files exist.

Ledger-availability checks use a gated competing writer and a controlled monotonic clock instead of a short contender deadline and fixed sleep. Transfer-budget checks explicitly advance mock timers instead of waiting for wall time.

#### Why

Fixed real deadlines made unrelated changes vulnerable to CPU and filesystem contention. Controlled waits exercise deadline handling deterministically, while real child-process and kill paths retain their assertions in isolation.

#### Decisions

The serial group contains attempts, run-diagnostic, lane-stdout, lane-identity and run-pr-check. Production timeouts, budgets and interfaces remain unchanged. Three consecutive full CI runs after merge remain the coordinator's responsibility.

### feat(findings): collect non-blocking observations in handover

#### What changed

Lanes report optional findings in their result. Foreman persists them locally and shows lane and coordinator observations in handover, scoped to the effective goal. The new finding command appends coordinator observations. Issue creation requires an explicit filing basis.

#### Why

Non-blocking observations should be available for founder selection without growing the issue backlog automatically.

#### Decisions

Keep existing results and ledgers readable. Invalid findings produce a disagreement without losing the lane outcome. Findings remain local and are not pruned.

## 0.119.0 — 2026-10-20

### feat(pair): centralize merge policy and refresh resume briefs

#### What changed

Pair loads its review loop on entering review, with stable section links for landing. The read-only `merge-plan` command determines auto-merge actions, required checks and CI wait budgets. Hand-back questions use identified decision headings and the repository's decision gate. Resumed Foreman lanes receive the complete current launch brief before the correction and attempt instructions.

#### Why

Long always-loaded instructions and duplicated merge policy drift across review rounds and resumed sessions. Reusing the launch composer keeps standing instructions and coordination boundaries available throughout the lane's lifetime.

#### Decisions

Merge planning reads GitHub and local review state without writing either. Active rulesets and classic protection define merge blockers; approval applies only to its reviewed head and target. Without a required bot review gate, absent CI consumes the CLI-owned wait budget before arming.

### feat(cli): share command definitions and explain effective config

#### What changed

Added a typed command definition helper and migrated handover and rearm without changing their interfaces. Added the read-only config --explain command with human and JSON output for implementer, launcher, refiner and lane settings and their sources.

#### Why

Shared parsing keeps commands consistent. Explaining the same resolution functions used at runtime makes configuration precedence visible without launching a lane.

#### Decisions

Required checkout paths retain handover's existing realpath and origin validation. Context checkout resolution reuses the existing resolver. Standalone readHandover callers retain their origin guard, while the migrated command checks once through the framework.

### feat(lanes): enforce exact Node pins at launch

#### What changed

Foreman pins Node 26.12.0 and requires Node 26 or later. Doctor compares exact Node pins exactly, and launch refuses a known mismatch against a three-part Node pin before composing a prompt. Other toolchain findings retain their reporting behavior.

Setup documents one shared, pinned Homebrew installation for every test-running account.

#### Why

Lanes and CI must test the same runtime, without drifting when Homebrew upgrades.

### feat(ci): support native macOS runner routing

#### What changed

The five non-release CI jobs prefer the organisation's `CI_MACOS_RUNS_ON` runner labels, falling back to `CI_RUNS_ON` and then `ubuntu-latest`. The development guide documents routing and rollback.

#### Why

Native macOS arm64 CI on llm-box aligns the test platform with implementer lanes. The separate override keeps the title and tracker workflows on their existing runners, while release stays on hosted Ubuntu.

## 0.118.1 — 2026-10-20

### refactor(coordinator): load event and playbook references on demand

#### What changed

Keep the coordinator core below a fifth of its original size and index event and playbook references by named anchors. Preserve the moved wording and verify links and content in the phrase suite. Include reference files in scenario provenance.

#### Why

Every coordinator wake loaded guidance for events and playbooks it did not need.

#### Decisions

Retain startup, shared grant policy and AFK rules in the core. Move the remaining guidance into the five declared reference files without changing the CLI playbook names.

## 0.118.0 — 2026-10-20

### feat(contract)!: define versioned command and watch output formats

#### What changed

Output format 1 defines closed schemas for watch events, coordinator-read command results and JSON runtime errors. Watch producers use a discriminated union. Producer tests enforce the schemas and require coverage decisions for new JSON commands.

All preview-capable command results now require `dry_run`, including live results. Preview actions and statuses use the live vocabulary. Consumers must read the flag before interpreting the proposed outcome. Human renderers label previews explicitly, and runnable check previews retain exit 0. Runtime failures under `--json` return `{error, exit: 2}` on stdout while preserving stderr diagnostics, usage handling and exit status semantics.

#### Why

The coordinator needs checked payload shapes and one reliable preview signal. Schema links replace field lists in the command reference so documentation and consumers share the contract.

#### Decisions

Output format 1 is independent of tracker contract 2 and snapshot format 1. Production does not validate output at runtime. Internal diagnostic boundary frames retain their existing wire format and translate at the command result boundary. Verify previews stop at the first Epic without assuming it was closed.

Legacy alert imports retain unknown historical check names instead of borrowing current-head evidence. Live seed preparation reports its required mode flag. Output schema loading and validator compilation are deferred until validation is requested, with each document parsed once.

### ci: run PR title and tracker lint on llm-box behind CI_RUNS_ON

#### What changed

The `Conventional PR title` and `Tracker lint` jobs read the organisation variable `CI_RUNS_ON` for their runner. Set to `["self-hosted","llm-box"]`, they run on the self-hosted `llm-box` runners; unset, they stay on `ubuntu-latest`.

#### Why

The organisation is close to its monthly Actions quota, and the title check bills a full hosted minute for about two seconds of work.

#### Decisions

One organisation variable is the switch, so clearing it returns these jobs to hosted runners without a code change. The `ci.yml` suites and `release` stay hosted until these jobs have run on `llm-box` for a few days.

### fix(ci): give the Tracker token read access to checks and workflow runs

#### What changed

The `Tracker` workflow's token can now read actions, checks and statuses, in addition to contents, issues and pull requests.

#### Why

Since #406, the lint snapshot reads the default branch's check rollup, including each check suite's workflow run. The narrower token got `Resource not accessible by integration`, so every scheduled `Tracker` run had failed since 2026-10-16.

#### Decisions

The workflow grants the read permissions instead of the query dropping fields, because lint's snapshot needs main health. `statuses: read` is included so commit statuses are not silently missing from the rollup.

### ci: run the ci.yml validation jobs on llm-box behind CI_RUNS_ON

#### What changed

Every `ci.yml` job except `release` reads the organisation variable `CI_RUNS_ON` for its runner, as the title and tracker jobs already do. Set to `["self-hosted","llm-box"]`, Foreman's main validation runs on the self-hosted `llm-box` runners; unset, it stays on `ubuntu-latest`.

#### Why

`ci.yml` used about 2,989 of the organisation's 5,537 hosted Actions minutes this month, and the organisation is close to its quota.

#### Decisions

`release` keeps its fixed hosted runner so the signing and App keys stay off the shared box. The three-part Foreman split and its test concurrency are unchanged.

## 0.117.0 — 2026-10-20

### feat(verify): report merged dependents and close completed parent Epics

#### What changed

Verify reports running dependent lanes and whether they started before each verified merge. The opt-in `--close-completed-epics` walk closes completed parents through the existing guarded issue-write path and reports ungated non-Epic parents. Reconcile includes the flag; the coordinator consumes verify output and queues existing merged-dependency causes.

#### Why

Blocker matching and hierarchy walking are mechanical work that should not depend on coordinator memory.

#### Decisions

Reuse the durable notice queue and completed-Epic closure guards. Held lanes retain their status-based recovery procedure. Walk failures remain notices after local merge recording and cleanup.

## 0.116.0 — 2026-10-20

### feat(notices): persist queued causes and founder notifications

#### What changed

Notify queues causes and flushes one ordered bundle per lane. Founder-notice records in-session notifications locally, status lists recent deliveries, and reconcile omits delivered Re-arm actions for the same attempt and head. Coordinator guidance uses the record instead of session counters.

#### Why

Notice deduplication must survive coordinator compaction and process restarts.

#### Decisions

A separate validated notices.json uses its own exclusive lock and atomic replacement, without holding that lock across delivery. Delivered entries expire after 30 days. Founder notifications record before messaging; lane notices mark only after a successful delivery.

## 0.115.0 — 2026-10-20

### feat(issue-write): append decisions and guard decision gates

#### What changed

Issue-write appends identified decisions and questions with idempotent retries, migrates legacy question headings, and guards decision-gate removal. Coordinator instructions use the new modes.

#### Why

Recording a ruling should preserve the rest of the issue and refuse stale bodies. Gate removal should use the current question state.

## 0.114.0 — 2026-10-20

### feat(hold): record coordinator holds and derive their state

#### What changed

`foreman hold` records a native blocker and dated coordinator decision idempotently, refusing unsafe body edits and legacy questions. Status lists active and ended holds; state, planning and reconcile share the same hold parser. Coordinator recipes use the command and structured status entries.

#### Why

Holds must survive coordinator restarts and compaction without relying on the model to interpret free text.

#### Decisions

Keep the existing contract decision grammar, founder-owned hold label and native-blocker occupancy rules. Legacy coordinator hold headings remain readable. Only stopped, exited or handed-back lanes retain ended holds in status for continuation.

## 0.113.0 — 2026-10-20

### feat(coordinator): report owed actions with reconcile

#### What changed

Added read-only `foreman reconcile` with ordered commands, shell-safe arguments and judgement playbooks. The coordinator consumes that result once per wake instead of re-deriving routing from event rows.

#### Why

Mechanical routing belongs in shared decision code and can be recomputed from current evidence when watch events are stale.

#### Decisions

Reuse currentPlan, deriveStatus, disarm/rearm decisions and notify dry runs. Keep refinement, semantic conflict review, post-merge checks and result-dependent parent closure in the skill.

## 0.112.0 — 2026-10-20

### feat(checks): enforce the post-merge attempt budget

#### What changed

Retain each check attempt and report its result class, budget and next step. Refuse attempts beyond three for the same issue, commit, check and recipe tree. Keep status projected to the latest attempt and publication tied to an exact attempt.

#### Why

The coordinator can recover its next action from the ledger without counting reruns in its context.

#### Decisions

Older Foreman releases cannot read a ledger after it contains multiple check rows for one issue. Downgrade after a second attempt is unsupported and fails every ledger-backed command with `invalid check record`; retain this release and fix forward. No automatic ledger downgrade is provided.

Keep issue-wide attempt numbers and existing publication markers. Compare recipe directory trees so unrelated merges do not reset the budget; changed recipes get a fresh budget.

## 0.111.0 — 2026-10-20

### feat(lanes): detect stalled lanes and select recovery rungs

#### What changed

Watch and status share a configurable live-lane stall verdict. Resume reports and applies deterministic recovery rungs, with reasoned overrides and fixed continuation messages. Repeated causes refuse without spending an attempt. The coordinator retains correction and escalation judgement.

#### Why

Timers, transport classification and recovery precedence belong in code so each reader and live action uses the same evidence.

#### Decisions

The optional stall threshold defaults to 240 minutes and adds no conformance rule or contract version change. Existing budget and admission guards retain precedence. Notify keeps its required message when resume's message becomes optional.

## 0.110.0 — 2026-10-20

### feat(refine): drive candidate selection and draft shape checks from the CLI

#### What changed

Added read-only `refine --next` with wake inputs, canonical draft paths and refresh or redraft dispositions. Apply reports structural gaps and refuses incomplete drafts. The coordinator delegates candidate accounting and structural acceptance to the CLI.

#### Why

Mechanical selection and draft shape checks were repeated in coordinator prose. Sharing current plan inputs preserves planning parity while keeping content review with the coordinator.

## 0.109.0 — 2026-10-20

### feat(watch)!: persist event delivery and unify PR attention

#### What changed

Watch records poll events in an append-only log before committing its baseline and advances a durable delivery cursor after each emit. Restarts replay pending events, migrate legacy alert and exit records, and recover torn or corrupt logs. Five PR event and status alert variants become `pr-attention` records with a reason, owner and shared fingerprint rule.

#### Why

A failed delivery could permanently lose a poll event. Separate alert identities also made watch and status disagree about ownership and recovery.

#### Decisions

Keep poll facts and main/release/merge memories in the baseline. The event log owns delivery and armed-PR deduplication; local action events keep direct delivery. The existing stdout-to-cursor crash window can repeat one event. Status keeps its string `alert` discriminator, with disarm thresholds implied by their presence.

## 0.108.0 — 2026-10-20

### feat(entry): parse skill arguments and expose route handoffs

#### What changed

Context reads raw skill arguments from host-written files or stdin, resolves per-skill flags and selectors, preserves remaining request text and supports repo-only issue intake. Routes expose argument templates and accepted flags, keeping prose at the entry for confirmation except for issue and investigation intake. Literal prose quotes survive parsing, and path flags expand leading home-directory notation. Review targets accept GitHub PR URLs and punctuation while refusing ambiguous references or a URL for another repository. All five skills use this shared parser and the entry uses the CLI route catalogue.

#### Why

Argument grammar and handoff mappings had drifted across five skills. Deterministic parsing and templates give every host the same interfaces.

## 0.107.4 — 2026-10-20

### fix(lanes): preserve harness output across relay failures

#### What changed

Identity lanes write stdout directly to a private file in the lane home. The relay tails the file, and recovery fills missing founder-side transcript bytes and handoff files. Liveness and stop follow both the broker and harness identities. Launch, resume and notify accept a positive `--start-timeout` in seconds, defaulting to 120.

#### Why

A failed pipe in the identity chain could interrupt harness output, and the fixed 30 second bound could classify a slow network start as hung.

#### Decisions

Keep the existing broker pid and add an optional harness process identity. Stop an unregistered harness if its initial registration frame fails. Recover through the existing sudo boundary, outside ledger locks. Read commands and dry runs remain read-only.

## 0.107.3 — 2026-10-20

### fix(lanes): gather reads and stop processes before taking the ledger lock

#### What changed

Resume, notify, stop and queue gather network evidence and stop processes before locking the ledger. PR-check revalidation and App check publication also run outside the lock, with a comparison before committing publication metadata. Launch shares its recording and replay helpers with the other budget writers. Stale evidence refuses with a retry hint.

A runtime guard rejects GitHub requests and process stops or signals while a ledger mutation holds the lock. Local file work, process identity probes and lane spawning remain allowed.

#### Why

Slow GitHub reads and process shutdowns held the lock long enough for concurrent writers to time out and miss ledger updates.

#### Decisions

Keep each writer's ordering explicit, with a shared gather helper and async lock scope enforcing the boundary. A changed record after a stop remains untouched for watch to reconcile; matching records are marked exited after a locked refusal.

## 0.107.2 — 2026-10-20

### fix(github): bound and classify every GitHub call

#### What changed

All GitHub reads, App writes and token or installation fetches share deadlines, classified failures and bounded retry backoff. Watch cancellation kills GitHub children. Reads recover from transient failures; writes retry only connection establishment and explicit rate limits, preserving uncertain outcomes for reconciliation.

#### Why

A stalled GitHub request could freeze watch indefinitely, cancellation left child processes alive, and primary rate limits failed immediately.

#### Decisions

Keep existing fetcher signatures using an AsyncLocalStorage context. Reset hints use one bounded rate_limit read after the first rate-limit failure. A repository check guards transport ownership and permits only named local credential probes outside it.

## 0.107.1 — 2026-10-20

### fix(lanes): share recorded process identity across lane consumers

#### What changed

Lane reads, admission, verification, re-arm and watch share the resume process identity check. Missing processes and reused pids free slots without waiting for watch. Lanes projects an exit reason; status alerts on unrecorded exits. Read commands leave the ledger unchanged. Launch records the pid and start time together after spawning, and process start reads use the C locale.

#### Why

Ledger status and pid existence alone kept dead lanes occupied or mistook unrelated processes for running lanes. A shared conservative verdict keeps uncertain identities occupied and lets watch record confirmed exits safely.

## 0.107.0 — 2026-10-20

### feat(skills): pair coordinator rules with named enforcers

#### What changed

Require enforcers alongside new coordinator and Pair implement rules. Inventory coordinator prohibitions with enforcement, judgement or a pending issue, and check the inventory across the skill directory. Refinement briefs request an Enforcer choice for behaviour changes. Remove guards already enforced by CLI refusals.

#### Why

Keep coordinator safeguards tied to observable enforcement rather than accumulating instructions and wording assertions.

### fix(watch): recover startup reads and enforce one watch per repository

#### What changed

Watch retries transient startup snapshot and release reads, classifies startup exits, quarantines corrupt baselines, and enforces a repository lock using the ledger's stale-owner rule. Successful polls save a separate heartbeat, shown with the watch pid in status. Unknown release reads continue retrying without requiring another default-branch commit.

#### Why

Network blips, damaged baselines and overlapping starts could stop or duplicate supervision while the founder was away.

## 0.106.1 — 2026-10-20

### refactor(planner): pass plan() inputs as one named object

#### What changed

The planner accepts a named `PlanInputs` object. All production and test callers pass their inputs by name, preserving planning results and defaults.

#### Why

Named inputs remove positional placeholders and let callers supply only the planner inputs they use.

## 0.106.0 — 2026-10-20

### feat(lanes): report repository toolchain mismatches

#### What changed

Doctor checks default-branch Node and pnpm pins against the lane login shell's tools. Launch reports the same comparison in JSON, human output and the lane prompt, without refusing mismatched tools.

#### Why

Make toolchain differences visible before a lane starts. No pins means no probe and no prompt change. Probes run outside the checkout with provisioning disabled and before the ledger lock.

### feat(lanes): close pull requests after a founder decision

#### What changed

Add `foreman pr-close` with founder authority, dry-run output, running-lane and auto-merge refusals, App-only closure and state read-back. Document it and route coordinator PR closures through it.

#### Why

A decided PR close should not require the founder to execute the command by hand.

#### Decisions

Require `--founder` without adding a grant class. Treat closing references and the branch issue independently as ownership evidence. Leave branches, commits and local records untouched.

### test(lanes): make the resume ledger-lock test reliable

#### What changed

The resume snapshot test gates an unexpected second snapshot read on the competing writer settling, and gives that writer 2 seconds to acquire the lock. Lock detection allows 10 seconds. A permanent injected delay confirms that legitimate locked work can exceed the former 150 ms bound.

#### Why

Real file and fsync operations can hold the lock beyond the old contender timeout under suite load. The test still requires exactly one snapshot read before locking and a successful resume and competing write. Production lock behaviour and timeouts are unchanged.

## 0.105.0 — 2026-10-20

### feat(journal): save scheduled activity reports and flag lessons reviews

#### What changed

Added `foreman activity-report --due`, founder-local scheduling and threshold configuration, private versioned reports, and bounded retention. Reports flag repeated causes and excessive cumulative attempts per merged lane, with lane identifiers and existing evidence paths. Documented a macOS user agent and stdout/stderr logs.

#### Why

Repeated failures and retry costs should be visible in a scheduled local report without requiring the founder to request the summary each day. Lessons judgment remains a founder-started workflow; reporting makes no GitHub calls and starts no model.

## 0.104.0 — 2026-10-20

### feat(lanes): resume base failures without spending automatic attempts

#### What changed

Lanes record bounded base/head evidence and link a Bug before continuing past unrelated check failures. Coordinators can resume a base-failed attempt with `--base-failure <bug>`, exempting it once per Bug per replacement lineage. Dry runs, reservations and lane displays use the same charged budget.

#### Why

Unrelated intermittent checks should stay tracked without consuming a lane's automatic attempts or requiring repeated founder rulings.

## 0.103.0 — 2026-10-20

### feat(journal): summarise local lane activity across repositories

#### What changed

Added read-only `foreman activity --since` with repeatable `--repo` selection and human or JSON output. Reports lane outcomes, retries, causes, attempt durations, notices, disagreements, refinements, slot-limit holds and evidence paths per repository and in total.

#### Why

Workflow reviews need a single local activity summary and an inventory of evidence paths across repositories.

#### Decisions

Share attempt and plan/refine counting with journal occupancy. Mark ledger fallbacks and pool raw duration samples for total percentiles. List evidence paths without reading contents or calling GitHub.

## 0.102.0 — 2026-10-20

### feat(refine): hand refinement drafts to the coordinator by file

#### What changed

Refine briefs name a deterministic draft path under Foreman's state directory. The drafter writes there and returns a path and short summary; the coordinator reviews and corrects that file and passes its path to dry-run and apply. Missing draft files produce a refusal finding with exit 1. Stdin remains supported.

#### Why

Returning full drafts to the coordinator and repeating them in apply heredocs consumes coordinator context. Sharing the file path removes that repetition.

## 0.101.0 — 2026-10-20

### feat(lanes): record structured attempt stop causes

#### What changed

Contract §7 accepts an optional closed-set cause. Outcome resolution validates lane reports, ledger and exit history retain the cause, and lanes and occupancy reports count recorded causes by attempt. Host failure recording supplies the derived host_failure cause.

#### Why

Supervision and failure reviews can count why attempts stopped without interpreting free-text notes. Existing results and local records remain readable.

## 0.100.0 — 2026-10-20

### feat(refine): include repository lane notes in drafting briefs

#### What changed

Refinement briefs include the optional repository lane note from the reported default branch SHA, with a dedicated heading and an optional JSON field. Missing or blank notes leave output unchanged. Refusals and writing modes do not read the note.

#### Why

Drafters need the same repository conventions that implementing lanes receive, so evidence plans use the right package commands and checkout preparation.

### docs(commands): give the command table its own heading

#### What changed

Added `### Command table` beneath `## Commands`, preserving the table and existing anchors.

#### Why

Lanes can declare `docs/commands.md#command-table` for table edits without unrelated command documentation changes making their specifications stale.

## 0.99.0 — 2026-10-20

### feat(status): mark PR merges that would hold releases

#### What changed

Status marks PR rows whose head fails a release prerequisite with optional `holds_release` check names and a human warning. Coordinator founder merge advice reads and reports that field.

#### Why

Make the release impact visible before a founder merges a PR with failing release prerequisites.

### test(watch): record which supervision changes watch does not report

#### What changed

Added deterministic watch characterization tests for changes-requested stalls, lanes running past recent p90 duration, non-required workflow completion, and disarm payloads without reasons. Each silent result includes a neighbouring condition that watch reports.

#### Why

Establish the current supervision gaps before designing alerts. Issue #550 records the evidence and routes missing signals to follow-up owners without adding events here.

### feat(planner): cap running lanes and hold launches during exclusive work

#### What changed

Add optional `lanes.max_running` to cap running processes and reserved launches independently of PR review WIP. Plan and launch hold new work during declared bounded reproductions and registered diagnostics, and require an idle machine before admitting a bounded reproduction.

Live `run-diagnostic` commands register machine-wide ownership until completion. `--shared` opts out for lightweight probes; dry runs never register. Dead or recycled runner PIDs cannot hold launches. Offline snapshots ignore live diagnostics, and scoped goals held by capacity report waiting.

#### Why

PRs waiting for review should not consume a process limit, and load reproductions need an idle machine to provide useful evidence.

#### Decisions

Keep contract version 2 and existing max_parallel and PR-check slot semantics. Use a separate diagnostic ownership registry, and conservatively hold a bounded reproduction's entire lane run. Admission reads do not stop existing lanes or prevent diagnostics registered afterward.

## 0.98.0 — 2026-10-20

### feat(refine): preserve existing choice bullets on apply

#### What changed

Refine apply refuses drafts that omit or reword live Choices made bullets unless they explicitly record each dropped choice and a reason. Human and JSON previews list kept, dropped and new choices. The drafting prompt and command reference document the format.

#### Why

Recorded constraints and filing choices must survive refinement without repeated manual restoration.

## 0.97.1 — 2026-10-20

### fix(lanes): preserve attempt budget after model host capacity failures

#### What changed

Recognise terminal capacity failures from retained lane evidence, persist them once per absolute attempt, and exclude them from the three automatic attempts. Stop automatic and delegated retries after five cumulative host failures per lineage. Expose host evidence in resume, planning and lane output, and route the coordinator through bounded host recovery before repeated-cause escalation.

#### Why

Model host outages consume infrastructure retries rather than the issue's lane work budget. Absolute reservation and archive numbering must remain stable across retries and replacement lineages.

## 0.97.0 — 2026-10-20

### feat(pair): write failing tests first for features and review added tests

#### What changed

Feature evidence plans require a test-only red commit before implementation and record failing and passing evidence in the PR. Pair reviews judge issue acceptance by behaviour and report proven repeated or instruction-breaking added tests as low, nonblocking findings. Both host READMEs describe the rules.

#### Why

Feature tests need evidence that they detect the missing behaviour. Review should protect useful coverage without enforcing issue-named test layouts or adding repeated cases.

## 0.96.0 — 2026-10-20

### feat(journal): retain append-only lane attempt history

#### What changed

Ledger checkpoints append private launch, resume, notice, exit and end events. Journal occupancy uses every recorded attempt, preserves time across notices and excludes stopped intervals. Older lanes retain a latest-row fallback.

#### Why

Replacing a process for a notice resets the ledger start time and hid earlier running time. A durable history makes attempt durations available without reconstructing archived transcripts.

#### Decisions

Infer transitions under the existing ledger lock without changing writer call sites. Append after the durable ledger write; an append failure propagates, and a crash between the two writes can lose events. History contains only event time, repository, issue, attempt, event kind and resulting status.

### test(lanes): reproduce stdout loss for a notified lane

#### What changed

Add hermetic stdout lifetime checks for notify replacements and fresh launches after their driver processes exit, plus a boundary-to-broker relay check. A fake harness writes 4 KiB every 20 ms, records write errors and its stdout kind, and must reach its own deadline with every byte captured.

#### Why

Field lanes reported broken-pipe panics after coordinator notices. These checks establish bounded evidence before changing the spawn or relay chain.

#### Decisions

Keep production code unchanged. The normal check uses a 2-second window; `FOREMAN_LANE_STDOUT_SECONDS` can lengthen it for bounded investigation. The synthetic relay does not exercise sudo or the pipe between separate OS users, so passing checks cannot clear that field path.

### fix(lanes): verify Node lane executables on Linux

#### What changed

Process identity probing resolves the executable when Linux reports Node's command name as `MainThread`, including after the Node binary has been replaced. The stdout regression harness waits for production identity verification and reports process probes if readiness times out.

#### Why

Linux Node 24 lanes were treated as unverifiable, causing notify to refuse valid running lanes and the default branch check to fail. Other command names and refusal of uncertain identities retain their existing behavior.

## 0.95.0 — 2026-10-20

### feat(coordinator): stop refinement drafts from prescribing tests and message wording

#### What changed

Refinement briefs leave test design to implementers and ask for the smallest reproduction of a reported bug. Coordinator draft review removes test prescriptions while preserving behaviour and scope.

#### Why

Align refinement with contract §6.1 so draft test plans do not become unintended implementation requirements.

## 0.94.2 — 2026-10-20

### fix(authority): preserve actions when adding grant classes

#### What changed

Authority updates accept repeatable `--add-allow` to retain existing actions. Replacement updates name every removed action in previews, receipts and terminal confirmation. The coordinator’s founder command uses the additive flag.

#### Why

Adding retry authority must not silently remove routine authority. Explicit `--allow` replacement remains available and now shows its changes.

### docs(contract): name behaviours in Done when, not tests

#### What changed

Contract §6.1 and issue-authoring guidance make Done when describe observable behaviours, with critical paths when the consuming repository defines them. Implementers choose the tests. Fixes reproduce the reported failure on old code, and Choices made records design, interfaces and behaviour rather than test-case lists.

#### Why

Prescribing test files, cases, counts, fixtures and undocumented message wording in issues couples tests to implementation details and creates unnecessary test volume.

## 0.94.1 — 2026-10-19

### refactor(health): give the release evaluator an explicit per-commit registration state

#### What changed

Release recovery selects its deciding commit using a single registration helper with `registered`, `awaiting` and `never` states. Contract §2 describes those states. Existing health and watch behavior and serialized lifecycle results stay unchanged.

#### Why

Release recovery had accumulated separate rules for absent, awaiting, skipped and neutral publication checks. An explicit state makes the commit selection easier to follow while preserving those rules.

#### Decisions

Keep `headOnly` as the policy switch between judging one release commit and a range of decided commits. Keep registration separate from classification so classification results contain only status, kind and failing checks.

## 0.94.0 — 2026-10-19

### feat(ci-profile): report a stale release skip as skipped instead of success

#### What changed

Generated release workflows use template v2: `release-run` guards and publishes under the release environment and concurrency slot, and the watched `release` job reports successful stale skips as `SKIPPED`. Real publications report `SUCCESS`; failed or cancelled publication jobs produce a failing reporter.

Intact v1 release files plan as updates and change only on apply. Modified files are retained. Title and non-release workflows stay v1.

#### Why

A stale no-op previously concluded `SUCCESS`, indistinguishable from publishing. The skipped watched check now uses the existing release classification to neither clear nor reopen an incident. Legacy workflows retain their earlier signal until reapplied.

## 0.93.6 — 2026-10-19

### refactor(watch): persist emitted release recovery fingerprints

#### What changed

Watch records release recovery fingerprints in `releaseRecovered`, evaluates recovery once per poll, and keeps `releaseCommits` for failure deduplication. Older saved states backfill recovery fingerprints once from their own window and remembered passes.

#### Why

Persisting recovery identity removes inference from remembered passing commits and window slices while preserving startup and legacy suppression behavior.

#### Decisions

Fresh baselines record recoveries already visible in their window. Fingerprints remain unbounded like the other durable deduplication sets. Lifecycle classification and admission rules are unchanged. A partial same-commit rerun that changes the failing check set can yield a new fingerprint and one additional recovery event.

## 0.93.5 — 2026-10-19

### fix(health): keep a skipped or neutral release head from reopening a recovered incident

#### What changed

Release publications consisting entirely of skipped or neutral matching checks, with satisfied prerequisites and complete policy evidence, report `none`. They leave recovery at the newest real release result for configured and detected releases. Status and verify show `none`; watch preserves one-time recovery events and fresh-baseline behavior.

#### Why

A filtered release job could reopen an already recovered incident and stop ordinary admission without a new publication failure.

#### Decisions

Keep pending, missing, failed, mixed publication results and non-head-only policies unchanged. Registration holds still apply to heads awaiting publication checks. The contract stays at version 2 with no config, schema, lint rule or persisted format change. A stale guard that concludes SUCCESS remains indistinguishable from a real publication, and the existing five-commit visibility limit remains.

## 0.93.4 — 2026-10-19

### fix(health): hold release incidents through check registration

#### What changed

Release recovery waits when a newer commit has checks but no release result yet, including when its checks have all finished. The latest release status remains `none`. Checkless commits, Pair review-only commits and commits with failed release prerequisites remain skipped.

#### Why

An older stale-skipped publication success could clear a release incident while the newest commit was validating. Config-declared incidents now keep ordinary admission stopped through that registration window; detected incidents remain advisory.

#### Decisions

Checks from any issuer and outside the policy count as registration evidence. The hold has no time bound, so unrelated checks can hold an incident open until the next commit. Only the gap before a workflow registers any checks remains uncovered. No config key, schema, lint rule, persisted format or JSON output changes; the contract remains at version 2.

## 0.93.3 — 2026-10-19

### fix(watch): preserve release recovery after a fresh open-incident baseline

#### What changed

Fresh watch baselines leave older release passes unremembered while a release incident is open. Head recovery and deferred recovery emit once for configured and detected releases; later passes stay deduplicated.

#### Why

Remembering a stale success at startup suppressed the later recovery event even though status showed the incident clearing.

#### Decisions

Keep the persisted watch-state shape and existing saved baselines. Older remembered passes retain their suppression; `foreman watch --fresh` opts into the new baseline rule. Closed incidents at startup still remember every pass.

## 0.93.2 — 2026-10-19

### fix(health): require head-only recovery for config-declared release incidents

#### What changed

Config-declared releases recover only at the newest commit with a release result. Pending, missing or failed newer results keep ordinary admission stopped. Later successful releases do not repeat a recovery event.

#### Why

An intervening stale-skipped release job concludes SUCCESS without publishing and must not clear an older incident once the newest release result registers.

#### Decisions

Commits with no release result remain skipped, including heads whose checks have not registered yet. During this registration gap an older success can temporarily lift admission stops. No schema, lint rule or contract version changes are needed.

## 0.93.1 — 2026-10-19

### fix(health): recover detected release incidents past commits with no release result

#### What changed

Workflow-detected release incidents recover at the newest commit with a release result, skipping commits without one. Watch emits recovery once for that commit, including when it is behind a release commit with no checks.

#### Why

Successful publication can push a `chore(release): …` commit without checks. Evaluating only that head kept recovered release incidents open indefinitely. A pending or failed newer release result still blocks recovery.

### fix(lanes): make the stale ledger lock test independent of host pids

#### What changed

The stale ledger lock test uses the pid of an exited child and asserts that probing it returns ESRCH before planting the lock. Reclaim, live-owner and unknown-owner assertions remain intact.

#### Why

The fixed pid 1234 could belong to a live or unreadable process on CI, causing the test to time out instead of reclaiming the stale lock. Production lock behavior is unchanged.

## 0.93.0 — 2026-10-19

### feat(health): alert on detected default-branch release failures

#### What changed

Status and watch detect publication workflows when no release policy is configured, report their source and alert with failing job and run evidence. The coordinator reports detected failures to the founder.

#### Why

Repositories with local PR validation can publish through Actions without declaring main health, leaving release failures invisible to coordinators.

#### Decisions

Config takes precedence. Detected releases remain advisory and recover only after the head passes; configured releases retain existing recovery and admission behavior. Workflow reads are cached by default-branch SHA in watch.

## 0.92.6 — 2026-10-19

### fix(supervision): accept scoped HTTPS project registries for diagnostics

#### What changed

Diagnostic seed preparation and execution accept credential-free HTTPS scoped registry mappings in project `.npmrc` files. Account configuration, YAML registry settings, unsafe URLs, credentials and transport overrides remain refused without exposing values.

#### Why

A project can select a private scoped package source while the founder supplies credentials only during explicit seed preparation. Diagnostics continue to install offline from the prepared seed.

## 0.92.5 — 2026-10-19

### fix(supervision): seed pnpm release-age metadata for offline diagnostic setup

#### What changed

Diagnostic seeds include the pnpm registry metadata cache alongside the package store. Offline setup uses independent, hash-verified private copies of both and retains the repository's release-age policy.

#### Why

Frozen offline installs need publish-time metadata to enforce minimumReleaseAge. Store-only seeds left setup blocked with ERR_PNPM_NO_OFFLINE_META.

#### Decisions

Seed format 2 adds a cache inventory and selects new keys. Existing seeds remain unused and need explicit preparation once. Online pnpm fetch populates the metadata; setup never refills or disables the policy.

## 0.92.4 — 2026-10-19

### fix(supervision): accept EROFS in the pnpm seed permission check

#### What changed

Accept read-only filesystem errors from seed write probes. Permission refusals identify the failing path and policy reason or filesystem error code without exposing file contents. ACL refusals locate the offending path while passing checks retain batched inspection.

#### Why

The macOS sealed system volume returns EROFS for its root write probe, causing correctly prepared diagnostic seeds to be refused. Path-specific reasons make remaining permission failures actionable.

## 0.92.3 — 2026-10-18

### fix(launch): gather reads before locked admission

#### What changed

Launch gathers GitHub, Pair configuration and identity probe evidence before taking the ledger lock. Admission and the final attempt budget check replay that evidence against the locked ledger. Identity is probed once.

#### Why

Slow admission reads held up other ledger writers. A stale gather now refuses with `ledger changed while gathering; retry` rather than reading under the lock or admitting from the unlocked hint.

#### Decisions

Keep local authority and grant validation, artefact writes, reservation, checkpoint and spawn under the lock. Capture read failures for the existing refusal precedence and gather fresh retry-ruling evidence before locking.

## 0.92.2 — 2026-10-18

### fix(launch): load the snapshot before taking the ledger lock

#### What changed

Live launch loads its full snapshot before taking the ledger lock. Planning, admission and attempt-budget rechecks still use the locked ledger, including running lanes and reviewed queued records that change during the load.

#### Why

A slow snapshot load held the ledger lock long enough for concurrent ledger writers to time out. Loading it first keeps the ledger available during that read.

### fix(supervision): route CLEAN disarmed PRs to lane or founder action

#### What changed

Watch and status report CLEAN, checked PRs left disarmed by a running or exited lane after a five-minute grace. The coordinator notifies a running lane to re-arm its own PR without spending an attempt, or notifies the founder when the lane cannot act.

#### Why

An approved and green PR could otherwise remain silently unmerged after its lane disabled auto-merge. Non-required local verification must not delay re-arming.

## 0.92.1 — 2026-10-18

### perf(lanes): recheck the resume attempt budget without snapshot loads under the ledger lock

#### What changed

Live resume loads one full snapshot before taking the ledger lock. Both locked attempt-budget rechecks reuse it and refresh only the resumed issue's body when retry rulings are consulted.

#### Why

Full snapshot loads held the ledger lock long enough for concurrent writers to time out. A fresh issue read still refuses a retry when its ruling has been removed.

#### Decisions

Keep both locked rechecks, including the reservation check after stopping and archiving. Authority and ledger data remain fresh; goal hierarchy uses the pre-lock snapshot, matching launch. Founder retries and lineages below the automatic attempt limit need no ruling read. Null or mismatched issue reads retain the original ruling; read errors preserve the existing failure paths. Launch is unchanged.

### fix(queue): load the snapshot before taking the ledger lock

#### What changed

Live `launch --after` loads its snapshot and checks goal scope before taking the ledger lock. Running lanes, attempt budgets and queued-record replacement still use the locked ledger.

#### Why

Slow snapshot reads held the lock long enough for other ledger writers to time out.

#### Decisions

Preserve refusal order and all exported interfaces. Queue records remain previews; execution rechecks admission after the blocker merges. Delegated goal issue reads in the locked attempt-budget check remain unchanged.

## 0.92.0 — 2026-10-18

### refactor(watch): wake refinement from the plan signal alone

#### What changed

Watch uses persisted plan refinement and released-lane occupancy as the sole
condition for `refinable-changed`. Idle release wakes only actionable refinement;
paused, zero-capacity and unchanged candidate signals do not wake it.

#### Why

One predicate replaces overlapping refinable-state and release triggers while
preserving actionable hold and last-stopped-lane wake scenarios.

### feat(launch): record the admitting plan without a separate reload

#### What changed

Live launches accept `--record` to journal their admitting plan. Dry runs and refused launches record nothing, including refusals at the final budget check. Queue and cancel modes reject the flag.

The coordinator records each live launch directly, and the command reference documents the flag.

#### Why

Coordinator launch passes no longer need a separate `plan --record` snapshot load before launching the reviewed batch.

## 0.91.4 — 2026-10-18

### fix(coordinator): drop dry runs that repeat live command checks

#### What changed

The coordinator runs mechanical writes directly and follows their live results. Previews remain for revision checks, the both-armed conflict pair, diagnostics, organization intake and model-written text. Compaction recovery follows that policy.

Refresh compares the live cleared reasons with the stale reasons already judged harmless and holds newly changed issues out of launch pending review.

#### Why

Repeated previews reload repository state without adding information to the live command's refusal checks.

### perf(lanes): reuse the launch snapshot for budget rechecks

#### What changed

Live launch loads one full snapshot and reuses it for the locked pre-spawn attempt-budget recheck. When that budget consults retry rulings, launch refreshes only the launched issue's body without mutating the admitting snapshot.

#### Why

A second full snapshot read delayed every live launch while holding the ledger lock. Refreshing the relevant issue retains the retry-ruling recheck while avoiding that repeated load.

#### Decisions

Launch and attempt-budget evaluation share one predicate for consulting rulings. Missing or mismatched issue reads retain the snapshot body; thrown read errors propagate before reservation. The authority store is still read fresh, while goal hierarchy data intentionally comes from the admitting snapshot.

## 0.91.3 — 2026-10-18

### fix(snapshot): batch freshness file reads and retry transient read failures

#### What changed

Snapshot freshness loads distinct revision/path texts in GraphQL batches of at most 50, sharing main texts across bases. Missing or incomplete blobs fall back to the contents API. The 10-file cap per base remains.

GitHub reads retry transport resets, timeouts and HTTP 5xx failures twice, with 250 ms and 750 ms backoff. Persistent failures retain the GitHub diagnostic. Writes are never retried.

#### Why

Individual file reads made snapshots slow and a single transient connection reset failed the entire command.

## 0.91.2 — 2026-10-18

### fix(verify): bound queries and probes by actionable lanes

#### What changed

Verification limits GitHub queries to actionable lanes and remaining local branches, batches result-named PR and head lookups, reuses local Git listings, and probes each checkout boundary once per run. Requested PR verification limits ledger evidence to its matching lane.

#### Why

Repeated verification previously queried every historical result and repeatedly inspected local branches and execution boundaries, making idle verification grow with ledger history.

#### Decisions

Keep failed and abandoned lanes actionable. Preserve historical branch cleanup through merged head lookups attributed by closing issues, branch issue numbers, then plain local result-file reads; only actionable result-named PRs are sent to GitHub. Cache successful and failed boundary probes only within one run. Keep persisted records and verification output unchanged.

### perf(authority): share and parallelize readiness goal reads

#### What changed

Readiness shares missing goal issue reads across its requested goal and stored grants for one run. Goal resolution reads missing hierarchy levels in parallel, in chunks of eight.

#### Why

Serial reads and repeated reads of shared closed ancestors delay coordinator readiness.

#### Decisions

Cache promises, including nulls and rejections, only within one readiness call. Keep traversal validation and error ordering in the existing depth-first walk, with fetched outcomes held separately until needed.

## 0.91.1 — 2026-10-18

### fix(coordinator): start the watch before reconciliation

#### What changed

Initial startup issues status, plan, lanes and authority reads in parallel, then checks readiness under `--afk`. Reconciliation waits until the watch starts. Verify and other long commands run in the background, with the dry-run result checked before live verify.

#### Why

Sequential startup reads and a verify timeout delayed the pilot watch and first launch. Starting the watch before reconciliation keeps lane events visible while long commands complete.

## 0.91.0 — 2026-10-17

### feat(supervision): alert when an exited lane leaves a required check missing

#### What changed

Status and watch report `required-check-missing` for an exited lane's armed PR after a five-minute grace period. The locally managed PR check remains with its runner, including while it waits for a slot. Watch remembers alerts per head and attempt across restarts. The coordinator resumes the lane through the existing stuck-lane ladder without asking.

#### Why

A lane that exits before starting a required check can leave auto-merge waiting indefinitely. Current-attempt transport evidence now routes recovery to the existing transient transport rung.

### fix(pair): retry transient GitHub network failures safely

#### What changed

Pair retries transient GitHub network errors up to four attempts with exponential backoff. Unsafe writes retry only on connect-phase failures; ambiguous failures report why no retry was attempted. HTTP errors retain their existing behavior.

#### Why

A brief connection drop should not stop a review or require a lane resume. Repeating a submitted review or comment must never duplicate a GitHub write.

## 0.90.1 — 2026-10-17

### fix(snapshot): keep saved PR checks within snapshot format 1

#### What changed

Pull request checks saved by `--save-snapshot` contain only name and state, so `lint --snapshot` accepts the saved file even when a pull request has checks.

#### Why

The writer included diagnostic metadata that the snapshot schema rejects. The regression test saves and replays a synthetic repository snapshot through the CLI.

#### Decisions

Keep snapshot format 1 and its schema unchanged. Existing invalid snapshots must be regenerated with the fixed release.

## 0.90.0 — 2026-10-17

### feat(coordinator): configurable model and effort for refinement drafters

#### What changed

Read optional founder-local coordinator.json settings for each host’s refinement model and effort. Context exposes the resolved settings and doctor validates them. Coordinator instructions pass those settings to drafters and always start Codex drafters without inherited history.

#### Why

Founders can control refinement spending independently of their coordinator session while keeping coordinator review of every draft.

## 0.89.1 — 2026-10-16

### fix(watch): skip verified merge replay after restart

#### What changed

A restored watch omits merge and successful source CI events when every closing issue has a merged ledger lane and a valid Foreman block declaring no post-merge check. It shares run-check's Foreman-block parser and reads each candidate issue once on the restart poll.

#### Why

Coordinator restarts and Monitor re-arms should not wake on work the ledger already records as verified. Checks still owed, uncertain issue evidence, failures, recovery signals, approval gates and lane exits retain their replay. Later polls retain normal merge events.

### test(lanes): wait for the launcher update in the lane boundary test

#### What changed

Share the fake Claude harness between the existing boundary test and a new delayed-rename test. Poll the launcher every 10 ms for the resolved model, with a 10-second deadline and exit status 2 on timeout.

#### Why

The fixed 80 ms delay could expire before the boundary finished persisting the launcher update on a loaded CI runner. Delaying launcher renames by 300 ms reproduces that stale read and verifies the harness waits for the update before reporting its result.

## 0.89.0 — 2026-10-16

### feat(coordinator): surface actionable refinement before waiting

#### What changed

Plans expose refinement capacity and ordered candidates. Watch persists that result and wakes refinement when it becomes actionable or its available work changes, including while a lane runs. The coordinator finishes its bounded pass and fresh launch check before waiting, resuming after urgent gates.

#### Why

Available lane capacity should be filled without founder input or an unrelated event.

#### Decisions

Keep the existing refinable-set and stopped-lane release triggers. Treat the plan-derived signal as a wake hint and preserve retry bounds and older saved-state compatibility.

## 0.88.1 — 2026-10-16

### fix(watch): reject stale lane death observations

#### What changed

Watch validates the observed execution under the ledger lock before recording an exit or its pending replay. Notice replacements keep their running status and execution identity.

#### Why

A notice can restart a lane within the same attempt while watch is polling. The older death observation must not overwrite the live replacement.

#### Decisions

Keep pending-exit and ledger formats unchanged. Write accepted pending exits under the ledger lock before committing their exit transitions, preserving recovery after failed state saves or emission.

## 0.88.0 — 2026-10-16

### feat(authority): check routine delegation before AFK startup

#### What changed

Add read-only `authority readiness --profile routine`, with repository and goal coverage, human and versioned JSON reports, and exact founder-terminal grant proposals. Gate initial AFK watch, launch and launch-capable recovery on fresh readiness.

#### Why

Missing or insufficient grants should be visible before unattended work starts. Existing grants remain reusable, while founder terminal consent and fresh per-action checks retain their boundaries.

### fix(release): bound release history lookup output

#### What changed

Publication and refreshed asset reconciliation read projected REST pages, retain draft visibility and refuse duplicate tags across the complete history. Hermetic regressions exercise large responses through the actual subprocess boundary and interrupted same-tag recovery.

#### Why

Capturing every historical release and its notes exceeded the child-process output buffer, blocking publication and retries as history grew.

#### Decisions

Keep the existing subprocess limit and command interface. Compute pagination from unfiltered page sizes, return only matching release fields, and preserve exact asset inventories and immutable publication.

## 0.87.0 — 2026-10-16

### feat(issues): explain the human rationale after Goal

#### What changed

Newly authored intake, coordinator and workflow issues place a short Why paragraph immediately after Goal. Tests cover templates, raw writer payloads, refinement preservation and lint compatibility.

#### Why

People reading an issue need its current friction and human context near the intended outcome so they can understand why the work matters.

## 0.86.0 — 2026-10-16

### feat(pair): make implementer attribution an explicit publication choice

#### What changed

Pair supports `implementer_attribution: on|off` through global, repository and launcher configuration. The compatibility default is `on`. Disabled publication produces no attribution command output and skips attribution body reads and writes at every review start, preserving existing PR content and identity facts. Foreman launch, resume and notify propagation is covered with synthetic tests.

#### Why

Repositories can reserve PR authorship for their owner without losing model and effort metadata or having removed footers restored by review initialization.

## 0.85.0 — 2026-10-16

### feat(authority): add organization-scoped issue intake and founder action reference

#### What changed

Authority help and the founder reference explain each grantable and reserved class, with examples and exclusions. The separately granted `organization-issue-intake` action binds existing source work to an explicit destination organization. `issue-intake` creates or reuses a destination issue and confirms a native source blocked-by relation through the Foreman App.

#### Why

Founders need discoverable permission boundaries and a bounded way for coordinators to file dependencies across sibling repositories without granting general external authority.

#### Decisions

Keep version-1 stores and existing destination-free receipts unchanged. Reconcile a stable operation marker through all destination issue pages before creation. Recheck current authority, actual ownership and both App installations before each write. Preserve destination issue identity on partial completion; unknown creation never automatically retries. Creation and linking remain separate GitHub writes without an exactly-once guarantee.

## 0.84.0 — 2026-10-16

### feat(diagnostic): prepare reusable offline pnpm seeds

#### What changed

Added explicit founder-controlled `prepare-diagnostic-seed` preview and preparation. Diagnostic pnpm setup and local PR checks select a seed from pinned dependency metadata and toolchain identity, probe credentials and permissions, copy verified regular files into disposable scratch, and install offline with a frozen lockfile. Missing material fails closed without a refill. Evidence and local check configuration digests include the seed identity.

#### Why

Private dependencies need prepared package material without placing registry credentials in the diagnostic account or allowing it to modify a shared store.

#### Decisions

Preserve executable package modes in the inventory and private copy. Exclude pnpm project registrations and unrelated fixture metadata. Keep founder registry destinations and transport separate from pinned project settings. Batch ACL checks and preserve interruption reasons. Always copy independent file contents; never import from the shared seed directly. Reject unresolved or executable configuration and unsupported dependency material. Conservatively refuse macOS ACL allow entries on seed paths and controlling ancestors. Document founder-run cross-user permission, installed-tool, cancellation and inventory checks; injected tests cannot establish those host properties.

### fix(watch): wake on failed required checks after lane exit

#### What changed

Watch and status detect failed configured required checks on an armed PR’s current head after its lane exits, including after successful Pair review. Coordinator guidance diagnoses these alerts through existing check-failure and recovery playbooks.

#### Why

An exited lane could leave an armed PR blocked indefinitely without waking the coordinator. The shared predicate now covers check runs and legacy statuses while preserving head-and-attempt deduplication and GitHub outcome precedence.

## 0.83.7 — 2026-10-16

### fix(lanes): enforce consistent budgets and finite delegated retries

#### What changed

Plan, launch, resume and replacements share one three-attempt budget evaluator. Founder recovery is explicit. Diagnosed coordinator rulings can consume a finite founder-issued retry allowance. Attempts and delegated credits are durably reserved together before a harness starts, preserving uncertain starts across restarts. Live ledger writers retain their locks regardless of age.

#### Why

Exhausted single-issue lanes recorded as exited or handed back could be readmitted. Unlimited reusable retry permission or lost start records could otherwise bypass the intended budget.

#### Decisions

Retry grants carry a lifetime total; spending stays in the repository ledger across revisions and replacements. Reads preserve version-1 ledgers, while reservations write version 2. Ambiguous starts remain blocked for founder reconciliation. Tracker contract and snapshot versions stay unchanged.

## 0.83.6 — 2026-10-16

- chore(style): enforce blank-line spacing alongside Prettier (#456) ([6a453ef](https://github.com/vulcancodehq/foreman/commit/6a453efbde6b2bb486775d04cb760394c0b58d7b)).

## 0.83.5 — 2026-10-16

### refactor: apply the comment audit of src, test, Pair and scripts

#### What changed

Move comment intent into private helpers, names and assertion messages. Correct invocation and terminal notes, remove the unused reproduction override and dead branches, and drop the unsupported Codex 0.155 prompt alternative.

#### Why

Keep the founder-selected audit cleanup explicit in code while preserving existing behavior and retained rationale.

### fix(workflow): reject . and .. repository segments in publish-backlog

#### What changed

Reject repository owners or names equal to `.` or `..`. Guard default receipt paths so they stay strictly within the publish-backlog state root, and regenerate the embedded stage copies.

#### Why

Malformed manifests could otherwise place publication receipts outside their state directory. Explicit `--state-dir` overrides remain a founder choice.

## 0.83.4 — 2026-10-16

### fix(lanes): release exited and handed-back lanes whose issue closed without a merge

#### What changed

Plain verify releases stopped, exited and handed-back lanes when their issue is closed without a merged closing or result-named PR. It preserves the locked status and attempt recheck, records the previous status in the journal, and keeps failed lanes held for the founder. Command documentation and coordinator startup instructions name the released statuses.

#### Why

Exited and handed-back lanes previously remained in local records after their issues closed.

#### Decisions

The journal owns the shared released-status list for both verification and journal validation. Upgraded readers accept existing stopped transitions and new exited and handed-back transitions. Older versions reject the new transitions; a downgrade needs those local journal lines removed by hand.

### refactor(workflow): replace two publish-backlog comments with test and catch structure

#### What changed

Split held-lock and intentional-hold publication tests into independent harnesses. Return the shared unusable-findings gap directly from the parser catch and refresh the embedded stage.

#### Why

Express the scenarios and error handling through structure, with a characterization test preserving all four unusable-findings results.

## 0.83.3 — 2026-10-16

### fix(lanes): clean up clones with deleted worktrees

#### What changed

Clone cleanup accepts missing worktree directories after checking their resolved location, lock state and unpublished commits. Verification can remove the clone and outputs and record cleanup as done.

#### Why

Git can retain a worktree entry after its directory is deleted. Resolving that directory previously failed with realpath ENOENT and left cleanup pending indefinitely.

### ci: run check on Markdown-only main pushes

#### What changed

Removed the Markdown path filter from hosted main validation. Added a regression test for push filters and guards against workflows that post shortcut commit statuses or dispatch PR checks.

#### Why

Foreman tests read README.md, AGENTS.md and docs/. Markdown-only main pushes must run those tests so documentation failures cannot remain hidden until the next code push.

## 0.83.2 — 2026-10-16

### docs(readme): restructure README into an overview backed by docs pages

#### What changed

Kept installation, quick start and a command index in the README. Moved the full CLI reference, architecture, development and session usage to dedicated guides, and merged setup and compatibility details into their existing pages. Added a documentation index and checks for command coverage, relative links, heading anchors and the README line ceiling.

#### Why

Readers can start with a concise overview while agents can read the complete CLI reference in one file linked from AGENTS.md.

## 0.83.1 — 2026-10-16

### fix(release): detect runtime lifecycle script changes

#### What changed

Release comparisons count changes to `preinstall`, `install` and `postinstall`, alongside `build` and `prepack`. Synthetic tests cover each install script and full reverts.

#### Why

A change confined to an install script changes the published package behavior and must trigger a release.

### fix(pair): synchronize API pushes in single-branch clones

#### What changed

API publication adds the published branch to origin's fetch configuration when Git cannot set its upstream. Local HEAD, the tracking ref and `@{push}` then resolve to the published head, including on repeated pushes.

#### Why

Single-branch and shallow clones can fetch the published commit explicitly but refuse upstream setup when their fetch refspec covers only the default branch.

#### Decisions

Try Git's upstream setup first, then use `git remote set-branches --add` and retry on failure. Existing wildcard fetch configuration needs no change.

## 0.83.0 — 2026-10-16

### feat(install): refresh packaged skills on global upgrades

#### What changed

Global npm installs refresh packaged skills for the installing user and configured lane user without failing installation. Doctor reports packaged skill drift and founder/lane Pair version drift.

#### Why

A package upgrade should keep linked skills current and make separate Pair upgrade requirements visible.

#### Decisions

The postinstall dynamic import explicitly invokes the hook; import.meta.main only handles direct execution. Pair remains a separate distribution step per user. Root installs skip linking, and lane refreshes use the existing noninteractive privilege boundary.

## 0.82.0 — 2026-10-16

### feat(pair): publish Git-mode pushes through SSH aliases and configured push remotes

#### What changed

Git publication accepts transports supported by Git, including SSH host aliases. It selects the branch pushRemote, then remote.pushDefault, then origin, and synchronizes the selected tracking ref after publication. API publication keeps its GitHub-origin interface.

#### Why

Pair sessions can publish to configured forks and use existing SSH aliases without changing API publication for Foreman identity lanes.

## 0.81.0 — 2026-10-16

### feat(lanes): create lane commits through the GitHub API so GitHub verifies them

#### What changed

Pair publishes lifecycle commits through a shared push tool. Identity lanes select API publication, preserving messages, paths, modes and tested trees while synchronizing local HEAD to the published commit. Fetched origin objects are reused, so merging a large base update does not re-upload its blobs. Other sessions keep Git pushes. Setup documents the founder verification and ruleset re-enablement steps.

#### Why

The lanes App cannot register an SSH signing key. API-created bot commits allow GitHub to sign lane PR commits so required signatures can be re-enabled.

#### Decisions

Use the REST Git data API for merge parents, rebases and exact tree preservation. API leases are non-atomic; each lane exclusively owns its branch. Live signature verification and settings remain founder setup steps.

## 0.80.0 — 2026-10-16

### feat(entry): route quality workflows and validate the consolidated scenario suite

#### What changed

Added investigation, verification audit and lessons routes with progressive guidance, scoped outcomes and atomic audit follow-up handoffs retaining the pinned revision, comments and caller goal. Extended synthetic scenarios across product/publication, local-check refusal and quality routing, with variant metrics, pinned artifacts and explicit coverage gap dispositions. The packaged host test follows the route catalogue and checks the new installed routes.

#### Why

Complete the five-stage entry and evidence suite without granting new filing authority or mistaking scripted checks for model behavior.

#### Decisions

Standalone workflow skills remain unchanged. Report version 1 gains additive keys. Live-model judgment, money cost and real diagnostic-account evidence remain explicit limits; the local host suite covers packaged entry.

### fix(lanes): report why lane clone cleanup fails

#### What changed

Failed clone cleanup reports the boundary exit status and a short cause without raw stderr. Timeouts report the terminating signal. The output directs startup failures to doctor and explains that pending cleanup retries on the next verify.

#### Why

The generic failure hid the removal cause and pointed to doctor even when setup checks could not diagnose it. Synthetic tests cover boundary emission, failure parsing and retrying the same merged PR through completion.

## 0.79.1 — 2026-10-16

### docs(workflow): list issue-reclassification in delegation references

#### What changed

Added issue-reclassification to planning and publication delegation lists and regenerated embedded stage references. A package-local test checks all ten references against both publisher validators, including reserved actions and detection of a missing class.

#### Why

The references omitted an action already accepted by the publisher. Specification delegation remains distinct from trusted runtime grants.

### test(hermetic): clear inherited Git command configuration in Pair and Workflow tests

#### What changed

The Pair and Workflow test bootstraps clear inherited Git command configuration, including numbered keys and values and GIT_CONFIG_PARAMETERS. Synthetic subprocess tests cover both forms of inherited SSH-to-HTTPS URL rewrites.

#### Why

Lane URL rewrites must not change synthetic fixture origins observed by either self-contained package suite.

## 0.79.0 — 2026-10-16

### feat(workflow): audit repository comments with bounded parallel readers

#### What changed

Add the standalone audit-comments skill with revision-pinned slice planning, coverage gaps, protected-comment classification and a prioritized cleanup plan. Expose audit in the entry catalogue and add mixed-language helper fixtures and bounded behavioral scenarios.

#### Why

Requested comment cleanup needs evidence about reader benefit and refactors before editing. Missing readers and uncertain rationale must remain visible.

#### Decisions

Use original wording informed by pinned MIT pstack material. Audit never edits code or files a backlog. Simulated scenarios establish helper plumbing and grading; live model judgment requires an explicit evaluation.

## 0.78.1 — 2026-10-16

### feat(distribution): add an installed host verification recipe

#### What changed

Add install, enable and pair-command checks around the imported real-host session harness, with disposable homes, loopback responses, retained evidence and safe dependency-link cleanup. Add recipe validation and synthetic runner coverage, plus local real-host runner checks.

#### Why

The coordinator needs a named post-merge check for installed Pair sessions without writing to the operator’s host configuration.

#### Decisions

Write original recipe files under test/hosts rather than publishing a development recipe as a skill. Reuse matching checkout dependencies and pinned hosts offline. Foreman owns orchestration and attempt outcomes.

### fix(lanes): report login shells that bypass the lane gh wrapper

#### What changed

Doctor checks that the lane user's /bin/zsh -lc resolves gh to the wrapper in ~/.local/bin, after the existing boundary probe passes. Setup guidance explains login profile PATH ordering and how the founder confirms it.

#### Why

Login profiles can put Homebrew ahead of the lane wrapper, leaving lane GitHub CLI calls unauthenticated even when the existing boundary probe succeeds.

## 0.78.0 — 2026-10-16

### feat(coordinator): settle consequential interfaces and prove risky assumptions during refinement

#### What changed

Refinement chooses routine, feature, bug, refactor or architecture paths. Consequential changes sketch callers, settle contested shapes and name a runnable critical assumption check. Coordinator review handles falsified, inconclusive and unavailable evidence before apply, preserves scope and files scoped redesign proposals for repeated friction.

Four synthetic scenarios and negative controls exercise the short path, concrete interface design, falsification before launch and reserved product decisions. Existing parser and evidence-plan behavior stays intact.

#### Why

Nontrivial issues need concrete ownership and evidence without mandatory design ceremony for routine changes.

#### Decisions

Reuse the existing investigation workflow and evidence plans. No parser, contract or exported interface changes. Scenarios are scripted delivery evidence; model judgment remains unmeasured. No external pstack source was read or copied.

## 0.77.0 — 2026-10-16

### feat(workflow): turn repeated failures into structural fix proposals

#### What changed

Learn-from-failures orders remedies from architecture and types through checks, tests and guidance, and requires causal evidence and synthetic reproductions. Proposals record alternatives, respect existing filing authority, and link superseded issues and successors.

#### Why

Repeated failures need tested proposals owned by the right component. Five synthetic cases exercise distinguishing signals and procedure requirements; they do not evaluate agent behavior.

## 0.76.1 — 2026-10-16

### fix(doctor): reject invalid options using the installed Pair schema

#### What changed

Doctor's existing `pair-config` check validates the launcher config layer against the implementer host's installed Pair schema. It reports rejected keys with their values and corrections, and diagnoses missing, incompatible or ambiguous schema capabilities.

#### Why

Invalid pass-through options such as `pair: {triage: true}` previously passed doctor and failed only when Pair read the lane launcher.

#### Decisions

Reuse the existing host plugin listing and leave cross-key compatibility to Pair after layers merge. Configurations without Pair options retain the existing probes and require no schema read. No tracker contract or Pair semantics change.

## 0.76.0 — 2026-10-16

### feat(coordinator): resolve technical questions through bounded investigation

#### What changed

Added the Foreman investigate skill, direct commands for both hosts, coordinator handoffs and a simulated investigation scenario with negative controls.

#### Why

Technical questions should use pinned source, history and bounded evidence before requiring a founder turn. Product decisions keep their owner, and missing capabilities remain explicit.

#### Decisions

Investigation returns evidence under the caller's scope and authority without GitHub writes or lane changes. Diagnostics are separate from post-merge acceptance. Simulated scenarios validate command delivery and grading; they do not measure model judgment.

## 0.75.0 — 2026-10-16

### feat(workflow): audit and repair verification recipe drift

#### What changed

The existing verification recipe skill now documents maintenance: bounded source audits, a consolidated feature map, isolated health-checked drives, separate drift/harness/regression classification, and repairs re-driven before handoff. Synthetic fixture scenarios exercise stale text, missing entry points, broken helpers, genuine persistence regressions and cleanup with retained evidence.

#### Why

Recipes need to keep describing and exercising the product as its implementation changes, without hiding product regressions or adding another verification format.

## 0.74.1 — 2026-10-16

### fix(lanes): report an unusable founder Node in the execution guard

#### What changed

The execution guard and doctor's lane boundary probe name the founder's Node executable when the lane user cannot execute it. Missing or unspawnable sudo and unexplained probe failures have distinct reasons; a probe reporting a writable path retains the lane-writable warning. Every non-zero guard result still refuses execution.

Setup guidance now requires every Foreman shell to resolve the shared Node installation, including shells opened before an install change.

#### Why

A shell still using Node inside a private founder home produced a misleading lane-writable warning instead of identifying the inaccessible executable.

### test(hermetic): clear inherited command-scope Git configuration

#### What changed

The Foreman test bootstrap clears inherited Git command configuration, including numbered keys and values and GIT_CONFIG_PARAMETERS. A subprocess reproduction covers both ways of inheriting an SSH-to-HTTPS URL rewrite.

#### Why

Lane URL rewrites must not change synthetic origins observed by tests. Context URL assertions remain unchanged.

## 0.74.0 — 2026-10-16

### feat(recovery): bind main incidents and reconcile repair filing

#### What changed

Stable incident keys and exact body markers bind triaged p0 Bugs across failing commits, and refinement preserves the markers. Incident filing reconciles retries, planning reports pending repair health, and goal sessions admit bound repairs and their complete prerequisites without invalidating the selected goal for incomplete recovery evidence. Coordinator guidance and a simulated lifecycle scenario cover diagnosis, gates, budgets and resumption.

#### Why

Repeated events, restarts and uncertain creates must follow the same repair rather than create duplicate p0 Bugs or resume ordinary work before main recovers.

## 0.73.0 — 2026-10-15

### feat(setup): generate and diagnose CI profiles

#### What changed

Add optional contract-2 CI profiles, versioned local workflow generation and a doctor check for workflow structure and required check issuers. Preview is read-only; apply preserves modified and unmanaged files. PR-gated migration pins the Foreman App before removing a recognized hosted dispatcher.

Foreman declares main-gated CI while retaining its hand-maintained workflows. GitHub settings remain founder steps.

#### Why

Repositories can adopt local PR validation and hosted main health with explicit lifecycle rules, repeatable setup and visible drift.

#### Decisions

Keep contract 2 because the new key is optional and previously prohibited. Keep the config adoption in this PR under the founder decision; upgrade installed Foreman to this merge's release and confirm its version before coordinator verification.

## 0.72.0 — 2026-10-15

### feat(checks): validate PR heads locally with trusted App results

#### What changed

Add opt-in `pr_check` configuration, isolated ordered command execution, machine-wide slots, recoverable ledger ownership, trusted App check-run publication and deterministic watch integration. Human PRs can use `run-pr-check` explicitly.

#### Why

PR-gated repositories need commit-bound local validation without hosted PR-check minutes. Missing isolation, interruptions and stale evidence remain unverified.

#### Decisions

Use the existing diagnostic account boundary and pin commands to default-branch configuration. Foreman's own PR gates and hosted main health checks stay as declared by the founder.

## 0.71.0 — 2026-10-15

### feat(coordinator): preserve delegated recovery decisions and replacement budgets

#### What changed

Recovery replacements share a durable three-attempt ledger lineage. Launch checks native relations, resume checks the lineage budget, and lanes reports it. Coordinator guidance checks recovery grants, answers delegated questions on new evidence, and preserves founder gates. A synthetic scenario covers grants, restart and exhaustion.

#### Why

Authorized recovery must advance across restarts without discarding unrelated questions or resetting attempts by filing another issue.

### feat(planner): refine ahead of armed blockers

#### What changed

Plans expose bounded `refine_ahead_candidates` for blocked draft or stale agent issues whose local blockers have armed closing PRs. The coordinator consumes these after ordinary refinable work, and human plans show their blockers.

#### Why

Drafting while a blocker finishes lets an issue become ready as soon as the blocker merges when the merge leaves its footprint fresh. Refine-ahead candidates stay blocked and use only remaining refinement lookahead.

#### Decisions

Keep derived states, admission and freshness rules unchanged. Add an additive JSON field and informative contract guidance without changing lint or contract version 2.

## 0.70.0 — 2026-10-15

### feat(coordinator): require seam or bounded evidence for intermittent bugs

#### What changed

Diagnostics report outcome and observation counts. Refinement, coordinator investigation and Pair handoff require a deterministic seam or declared bounded evidence for intermittent defects, repeating the trigger after repair and handing back inconclusive evidence.

#### Why

An isolated passing run or zero observations within a budget cannot establish absence of an intermittent defect.

## 0.69.0 — 2026-10-15

### feat(lanes): fix in-scope own-PR check failures and yield held lanes to prerequisites

#### What changed

Shared lane and Pair principles classify own-PR failures by causal evidence. The coordinator can rule in scope, authorize a clarification, or hold a stopped lane on a separate prerequisite. Native blockers release stopped-lane and held-PR occupancy until closure, without releasing live processes or allocations. Synthetic scenarios and admission tests cover the policy and yield boundary.

#### Why

Caused regressions need repair in the same PR. Unrelated prerequisites need a coordinator-owned transition that frees capacity instead of deadlocking behind the blocked PR.

#### Decisions

Yield derives from visible open native blockers and the existing ledger, including across restart. Incomplete evidence without a visible blocker retains occupancy. No contract, result format or Pair review algorithm changes.

## 0.68.0 — 2026-10-15

### feat(planner): admit recovery work and its local prerequisites while main CI is red

#### What changed

One deterministic recovery classifier now governs plans, direct and queued launches, and resume. Recovery includes transitive local prerequisites. Snapshots optionally carry main check evidence; coordinator startup, event and refinement guidance consumes plan eligibility.

#### Why

A red default branch previously stopped queued repairs and coordinator refinement along with ordinary work. Recovery can now progress while ordinary admission remains stopped, without widening goals or bypassing other gates.

### feat(diagnostic): run bounded diagnostics in a credential-free account

#### What changed

Add `run-diagnostic` with isolation probes, an independent checkout at a pinned commit, frozen setup, bounded argv attempts and retained local evidence. Document the macOS account setup and coordinator diagnosis workflow.

#### Why

Coordinators need to test a hypothesis without modifying the source checkout or treating diagnostic evidence as post-merge acceptance.

### ci(check): split the Foreman suite across parallel runners

#### What changed

Main CI runs the Foreman suite as three parallel jobs: the scenario catalogue with typecheck, and every other test file in two Node test shards, one with the CLI help smoke step. The aggregate `check` fails when any part fails.

#### Why

After #400 the Foreman suite was the critical path of `check`, at about 4 of its 5 minutes.

#### Decisions

The scenario test runs alone because Node's `--test-shard` alone put both heavy files in one shard. The other files are globbed, so new test files always run, and split with `--test-shard`.

### test(diagnostic): check diagnostic survivors portably on Linux

#### What changed

The diagnostic timeout test reads process environments from `/proc` on Linux and
keeps `ps -E` on other platforms. It also confirms its own environment is readable
so the Linux survivor check cannot pass without inspecting process environments.

#### Why

Linux procps rejects the macOS-only `ps -E` option, failing main CI after the
diagnostic tests were introduced. Production diagnostic behavior is unchanged.

## 0.67.0 — 2026-10-15

### feat(contract): separate main health and release policies with incident evidence

#### What changed

Added issuer-aware default-branch health and opt-in publication policies, shared classification and bounded incident evidence across watch, status, queued admission, verify, handover and goal progress. Newer relevant successes establish recovery; PR-only or incomplete evidence cannot clear incidents.

#### Why

PR merge gates, source health and publication readiness belong to separate lifecycles. Recovery consumers need stable evidence without private diagnostics.

#### Decisions

Contract 2 and snapshot format 1 remain compatible through optional fields. Legacy health evaluates present merge checks excluding Pair review. Publication policy is opt-in; live configuration and the five-commit polling window are unchanged.

### ci(check): run suites concurrently, skip unchanged packages and trim redundant tests

#### What changed

Main CI runs the Foreman suite two files at a time, and the Pair and workflow suites in their own jobs only when their package (or `contract/` for workflow) or the shared toolchain changed since the last passing `main` run. A single `check` job aggregates the results for main health and release. The scenario catalogue runs once per variant, and skill and CLI help checks read help in-process.

#### Why

The private runner has two vCPUs, so Node ran the CPU-bound Foreman suite one file at a time, and the Pair suite ran after it on every push, although few pushes change Pair. `check` took about 12 minutes.

#### Decisions

Selection diffs against the last passing `main` run, so a later unrelated commit cannot hide a package failure; a manual dispatch runs everything. Concurrency is set in CI only, keeping local defaults. Both scenario regressions run in one candidate pass and assert the union of their targets.

## 0.66.0 — 2026-10-15

### feat(planner): include open local prerequisites in goal-scoped plans

#### What changed

Goals selected under an epic include open local prerequisites with native dependency paths. Plans, progress and scoped lifecycle operations share this effective scope while reporting selected targets separately. Explicit exclusions remain blockers, and incomplete dependency reads refuse expansion.

#### Why

Supporting work outside an epic must be actionable without changing the founder-selected outcome or rewriting hierarchy.

### test(distribution): remove skill-link fixtures without following symlinks on macOS

#### What changed

Remove skill-link fixtures with `unlinkSync` and use recursive removal only for the real directory fixture. Preserve every operator-owned-file assertion and its order.

#### Why

On macOS with Node 24.12.0, `rmSync` throws `ERR_FS_EISDIR` for a symlink to a directory. Unlinking removes the link itself, including the foreign link that targets the test sandbox.

### test(checks): wait for the cleanup step before crashing a recorded-result run

#### What changed

The recorded-result recovery test waits for the child's cleanup-start signal before killing it, then checks that the ledger contains the result. The child emits that signal as it enters its hanging cleanup step.

#### Why

Polling for the result could kill the child between the ledger rename and lock release, leaving a lock that times out on restart. Entering cleanup proves the result-writing call has returned and released the lock.

## 0.65.0 — 2026-10-15

### feat(contract): gate Foreman PRs on review and keep main check as health

#### What changed

Added optional `health.required_checks` with a fallback to merge checks across admission, status, watch, verification, handover and goal progress. Foreman PRs use review and title gates; hosted checks run on main and gate releases. Test suites preload temporary homes, controlled executable paths, shell startup and synthetic Git configuration.

#### Why

Avoid hosted PR validation minutes while retaining default-branch failure detection and portable local evidence.

#### Decisions

Contract remains at version 2 because existing conforming configuration could not contain `health`. The coordinator removes the old required `check` rule after review approval and a passing Linux branch run, then upgrades the installed CLI after release before post-merge verification.

## 0.64.0 — 2026-10-15

### feat(coordinator): use durable delegation consistently in interactive and AFK sessions

#### What changed

Coordinator and entry skills use the same durable grants in interactive and AFK sessions. Startup and recovery reload authority; delegated questions retain founder gates. The synthetic runner exercises intake, published questions, reclassification, closure, restart and revocation through real command processes and dry runs.

#### Why

Covered decisions should continue without repeated founder questions, including after compaction. Availability alone must never authorize a decision.

#### Decisions

`--afk` now parks uncovered implementation choices and scope amendments that it decided through 0.63. Existing `afk —` decisions remain history; founders can issue scoped grants from their own terminal. The lab records the absent synthetic OS lane boundary as a context limitation; live App writes and real compaction delivery remain outside its evidence.

## 0.63.0 — 2026-10-15

### feat(issue-write): close evidenced work and reclassify human items under scoped authority

#### What changed

Issue closure verifies remote reasons and duplicate targets, supports matching retries, and checks scoped authority for duplicate and not-planned decisions. Human leaf reclassification preserves unrelated gates and moves work through draft refinement.

#### Why

Routine completion uses GitHub evidence; product abandonment and human-to-agent changes need explicit authority. Read-back detects conflicting outcomes and retries avoid duplicate writes.

## 0.62.0 — 2026-10-15

### feat(decide): resolve authorized questions and reconcile their gates

#### What changed

Added `foreman decide` with founder or grant authority, individual question links, revision checks, read-back verification and idempotent body/gate reconciliation. Shared goal coverage resolution with `authority check`. Updated command documentation and coordinator answer instructions.

#### Why

An answer must preserve unrelated questions and decisions, respect current authority, and keep decision gates while blocking questions remain.

### feat(workflow): preserve decision identities and delegation through backlog publication

#### What changed

Planning emits manifest v2 with scoped question owners, source identities and founder delegation bounds. Publication validates those bounds against the specification, preserves decision gates and refuses forged answer evidence. Standalone and embedded stages share the same behavior.

#### Why

The execution coordinator needs to distinguish an unresolved product decision from a human action and from a permitted implementation choice. Publication records intent; trusted runtime grants remain separate.

#### Decisions

Keep v1 validation, receipts and publication markers unchanged for applied batches. Document explicit migration for specifications, unapplied manifests and legacy tracker questions. Exercise publication and real Foreman decision resolution offline for both package forms.

### feat(issues): file explicitly requested work before repository onboarding

#### What changed

Add explicit unmanaged issue creation using existing repository capabilities, exact-match reconciliation for every create, and uncertain-outcome reporting. Personal repositories retain milestones when issue types are unavailable. Definite GraphQL rejections stop with their diagnostic; uncertain failures preserve it for reconciliation. Issue filing accepts a founder-named repository without a checkout and uses a direct filing request or scoped grant as authority after showing the payload and dry run.

#### Why

Founders can record one issue before onboarding a tracker while planning and launch remain behind the existing configuration and contract gates. Retries check for a matching recent issue before creating again.

### fix(ci): give the check job enough time for the test suite

#### What changed

Raised the CI `check` job timeout from 10 to 20 minutes.

#### Why

The suite takes about 6–10 minutes. The 10-minute limit cancelled run 38709580420 during `pnpm test` without reporting a failing test.

#### Decisions

Use 20 minutes to give about twice the longest reported successful run's duration. Raising the limit preserves the suite; optimizing it would require timing evidence that has not been gathered. The report and release job limits remain unchanged.

## 0.61.0 — 2026-10-15

### test(scenarios): add behavioral entry and lane principle regression scenarios

#### What changed

Added an isolated sequential scenario runner with simulated, loopback and explicit live modes, observable action/artifact graders and revisioned JSON reports. CI covers the stage 2 catalogue, negative controls and deliberate route/comment-rule regressions. Local host tests cover headless entry expansion, resume, read-boundary probes and a Codex claim-only loopback run.

#### Why

Routing and coding guidance need observable evidence beyond prompt-text assertions. Simulations establish fixture and grader behavior while reports explicitly distinguish them from real-model evaluations.

#### Decisions

Use headless drivers: both pinned hosts expand the entry and resume sessions. Document the live read-isolation limit because Codex workspace-write permits the outside-lab synthetic canary read. No real-model calls were made.

### feat(contract): identify decision questions and separate them from human actions

#### What changed

Questions and decisions can carry issue-scoped identities, explicit answer and supersession links, declared owners and planning sources. Lint detects duplicate IDs, invalid links, owner mismatches and ambiguous legacy questions. Status and handover show unanswered questions and human completion tasks.

#### Why

An unrelated later decision must not close another question. Human actions need different evidence from founder decisions or machine investigations.

#### Decisions

Retain contract 2, snapshot format 1 and the legacy decisions API. Identities live in body headings; ambiguous legacy gates require explicit migration. Bodies record authority claims but do not authenticate consent.

### feat(authority): persist scoped founder delegation

#### What changed

Added validated local authority grants, durable receipts, a deterministic evaluator and the `foreman authority` show/check/grant/update/revoke commands. Read commands and dry runs never write. Live issuance requires terminal confirmation; checks require lane identity. Process tests cover recovery, goal boundaries, retries, revocation, forged tracker text, store integrity and lane environment isolation.

#### Why

Explicit founder delegation needs to survive process restart and compaction without treating tracker text or lane output as authority.

#### Decisions

The founder-owned config store stays outside the ledger and contract. Consumer integration is left to the stage's dependent issues. History digests exclude the history field to avoid self-reference. The OS permission check remains a founder-run setup check; synthetic tests prove only the environment and store-validation portions.

## 0.60.0 — 2026-10-14

### feat(lanes): share coding and comment principles across implementation and review

#### What changed

Fresh, resumed and notified lanes receive shared coding principles. Pair implementation and review fixes inspect changed comments and run a narrow diff check before pushing; existing PR review judges redundant narration with evidence.

#### Why

Keep behavioural code and tests concise while preserving useful rationale, constraints and tooling directives, and keeping review history in PR responses.

#### Decisions

Pair owns the canonical text; a drift test checks Foreman's prompt copy. The detector operates only on added comment lines and leaves semantic judgments to review. No new review role or runner subcommand is added.

## 0.59.0 — 2026-10-14

### feat(entry): route requests through a unified Foreman entry

#### What changed

Add the explicit Foreman entry and a read-only, host-aware routes catalogue with capability checks, installation fixes and isolated installation/session coverage.

#### Why

Give the founder one entry for existing execution, status, setup, issue filing, product planning, publication and Pair review workflows while preserving direct specialists and their authorization boundaries.

#### Decisions

Availability follows doctor's user-level skill rule. Loopback host scenarios prove installation and discovery; behavioral routing evaluation belongs to #347.

## 0.58.0 — 2026-10-14

### feat(distribution): generate self-contained Foreman and Pair host distributions

#### What changed

Generate committed-source distributions with standalone Pair host trees, seven workflow exports, a Foreman tarball and a format-2 compatibility receipt. The standalone installer verifies files, prints user-scope install and rollback commands, and links skills while preserving operator-owned content. Imported pinned host adapters and session fixtures retain recorded source blob provenance.

#### Why

Operators can install, replace and roll back components without retaining a development checkout. Canonical runtime sources stay in one place; executable copies exist only in generated artifacts.

#### Decisions

Real pinned-host tests run locally in disposable homes; the required CI gate is unchanged. Tests cover same-version cache replacement, format-1 cutover, standalone Pair configuration, copied stages and loopback terminal sessions. Registry dependency resolution, real model authentication, later host versions and signed release archives are outside this evidence. Format-1 cutover uses a synthetic receipt; verification checks integrity without a Git or signature anchor. Retain prior releases for rollback.

Follow-ups: #370 adopts verify-hosts as a recipe; #371 evaluates hosted-CI coverage and cost.

### feat(release): publish coordinated workspace artifacts

#### What changed

Checked-main releases publish the existing Foreman npm assets alongside a complete distribution archive, checksum and compatibility receipt. Draft retries embed the registry's exact tarball and verify the full asset inventory before finalization. Shipped Pair/workflow changes now trigger coordinated releases.

#### Why

Operators need a compatible CLI, Pair and workflow set with verified installation and a retained rollback path. Signed synthetic release fixtures exercise interruption, recovery, stale runs, workflow preview and both host installations. The source-ownership guide maps legacy commands and tracker dispositions without changing either legacy repository.

## 0.57.0 — 2026-10-14

### feat(workspace): import the canonical Pair runtime

#### What changed

Add a self-contained Pair 0.29.2 workspace package with the canonical runtime, lifecycle skills, schemas, MIT license and synthetic tests. Root checks run both Foreman and Pair suites and verify imported blob identities, source execution and ownership boundaries.

#### Why

Develop Foreman and Pair in one workspace while preserving existing standalone interfaces and installed-plugin integration. Provenance records imported assets and excluded historical records; existing Foreman release contents remain isolated from the workspace package.

### feat(workspace): import the portable workflow skills

#### What changed

Import seven draft workflow skills, embedded stages, publisher helpers, contracts and synthetic tests from skills 317bef7 into a self-contained workspace package. Root checks validate source provenance, dependency boundaries and standalone copies.

#### Why

Maintain planning and quality workflows beside their consumers while preserving independent use, source bytes, licensing notices and validation limits. Historical private cases and unresolved source issues remain linked in provenance.

### feat(contract): validate workflow and Pair compatibility from one versioned interface

#### What changed

Added private contract workspace entry points and interface metadata for Foreman, Pair and workflow. Workflow tests resolve the snapshot schema from its owner instead of a copied fixture. Foreman's version constants check schema values at module load, the sweep Pair floor is exported, and unsupported recipe versions have a specific refusal.

Offline integration tests run both publisher examples against the real Foreman CLI, validate generated recipe entries, and send Foreman's launcher output through Pair's schema and config reader. They check incompatible versions and shapes, interface ownership and acyclic workspace dependencies. The README records compatibility ownership, probes and standalone adapters.

#### Why

A consolidated workspace needs executable evidence that its separately owned components agree, while copied skills and the published Foreman tarball retain their existing surfaces.

#### Decisions

The founder's 2026-10-14 ruling preserves the constants' literal types (`2` and `1`), checking each against its schema const without changing consumers. The npm dry-run file lists before and after adding the nested package were identical, with no nested package manifest included.

Existing refusal behavior stays intact: unsupported config contracts are lint findings (exit 1), and Pair reports boolean `triage` as requiring a nonempty string. Tests assert these observed messages rather than changing either implementation to fit the refinement's predicted diagnostics.

Evidence is offline: launcher compatibility covers workspace Pair 0.29.2, not installed host plugins or older releases. Publisher checks cover synthetic snapshot mode, not live GitHub or branch protection. Installed-plugin and rollback coverage belongs to #343.

Tracked early validation of pass-through Pair options separately in [#368](https://github.com/vulcancodehq/foreman/issues/368); this PR preserves current launcher behavior.

### fix(workflow): keep planning revisions verifiable after squash merges

#### What changed

Planning defaults to SHA-256 of the exact final specification bytes. Optional founder-requested Git revisions require locally evidenced reachability from the planning home's default branch and matching specification bytes. Existing matching Git manifests remain current. Publisher errors distinguish missing commits from missing specification paths and explain recovery without rewriting a manifest. Canonical skills and guided stages are synchronized.

#### Why

Squash merges and branch pruning can remove planning commits. Ownership of [skills#89](https://github.com/vulcancodehq/skills/issues/89) is imported and its fix delivered by Foreman #342; the historical source issue remains untouched.

#### Decisions

A synthetic repository commits the specification on a feature branch, squash-merges it, deletes the branch and prunes the commit. Its hash-based manifest still previews successfully; the missing Git revision returns the actionable error. Text assertions check the standalone and guided planning method. These checks do not run an agent through plan-release: the fixture writes the hash manifest directly, so evidence establishes the documented method and publisher behavior, not compliance by a planning session.

## 0.56.2 — 2026-10-13

### fix(coordinator): convert a needs: human item to agent work on the founder's ruling

#### What changed

The coordinator skill lets the coordinator remove `needs: human` and set `spec: draft` in one `foreman issue-write` call, after it records the founder's ruling that the item becomes agent work. It still never removes `needs: human` otherwise, nor `needs: approval`, `foreman: hold` or `foreman: paused`.

#### Why

After the founder chose an option on a `needs: human` item, the coordinator asked the founder to swap the labels by hand, although `foreman issue-write` already allows both writes.

#### Decisions

Only the founder's own message in the current session authorizes the conversion, as for a decided founder step. A recorded Decision heading or other tool text alone does not.

An issue with sub-issues is never converted, because contract §3 may require its gate. The remaining work is filed as a new agent sub-issue instead.

## 0.56.1 — 2026-10-09

### fix(coordinator): describe configured lane identity in founder step guidance

#### What changed

The decided founder step guidance distinguishes legacy lanes without `lane.json` from configured lanes using the lanes GitHub App under a separate macOS user. It explains that configured lanes can still edit issue and PR text, so App authorship does not authorize a founder step.

#### Why

The restricted lane identity introduced by #313 makes the founder-login warning conditional. The existing in-session authority rule and permitted founder writes remain unchanged.

## 0.56.0 — 2026-10-09

### feat(lanes): run implementer lanes under a restricted lane identity

#### What changed

Launch, resume and notify share an optional lane identity configuration and macOS user boundary. Configured lanes receive a narrowed environment, use HTTPS Git transport and their own clone, Git metadata, home and credentials, and refuse an unusable boundary. Doctor checks the separate App permissions, founder credential isolation, lane authentication and SSH signing. A founder-owned broker safely relays private lane outputs into a protected handoff directory, and secrets stay out of sudo argv. Setup documents the user, separate clones, token helpers and rollout.

#### Why

Implementers should not inherit the founder's stronger GitHub identity or be able to read the coordinator's App key. The OS user boundary protects stored credentials as well as the environment.

#### Decisions

Follow the founder’s #313 identity decision and coordinator’s lane-only clone revision (#319): enforce once lane.json exists, preserve legacy launch and doctor/init readiness when absent, mint tokens inside the lane boundary, and retain signed commits. Real macOS and first-lane checks remain founder setup evidence; CI uses synthetic probes.

### test(skills): cache CLI help output in the skill guidance tests

#### What changed

The coordinator and setup guidance tests lazily cache CLI help output per command for each test run. The coordinator test also reuses one lazy global-help result. All documented flag assertions and help-process failure messages remain unchanged.

#### Why

Repeated help processes accounted for about 120 seconds in CI. Reusing their output reduces test time as the guidance grows while retaining the same checks.

## 0.55.1 — 2026-10-09

### fix(coordinator): reconcile founder step confirmation with the founder notification limit

#### What changed

Decided founder steps request confirmation in a separate in-session message, at most once per decided step for recorded-only evidence and once per step after each compaction. Confirmation applies even after a Founder notification and outside the critical path, without consuming the notification limit.

#### Why

The prior guidance required renewed authority after compaction through a notification that could already have reached its per-session limit or whose critical-path trigger did not apply.

#### Decisions

Follows the founder's 2026-10-09 decision in #312. The Founder notification's trigger and limit stay unchanged. Tool text, recorded headings and compaction summaries still never authorize credential writes. Guidance tests cover the documented rule; they do not exercise a live coordinator or compaction.

### ci: give the required check a ten-minute budget

#### What changed

The `check` job in `.github/workflows/ci.yml` now has a 10-minute limit instead of 5, the same as the `release` job. No step, test or check was removed.

#### Why

The `Run pnpm test` step takes 3 to 4.6 minutes on the runner, so the 5-minute job limit cancelled required checks on PRs whose tests had all passed. PR #317 hit the limit on three attempts, and runs 37605930057, 37788230556, 37927742336 and 37930683642 passed only on a re-run. Test files run one after another on the runner. One `test/skill.test.ts` test takes about 110 seconds of the suite because it starts the CLI's help for every documented flag.

#### Decisions

Speeding up the help-flag tests is left to a follow-up issue. `test/skill.test.ts` is being edited by the open #312 lane, and that lane cannot land until this change does.

## 0.55.0 — 2026-10-09

### feat(issue-write): close completed Epics and decided issues through the App

#### What changed

Added validated completed-Epic, not-planned and duplicate closure modes, with dry-run arguments and App writes. Coordinator guidance closes completed parent Epics after verified merges and follows recorded closure decisions.

#### Why

Completed containers and decided issues should not stall unattended supervision waiting for the founder to run a close command.

#### Decisions

Kept the merged-PR closure path unchanged. New modes refuse incomplete evidence and open children. Decision closures accept recorded decisions through the App; founder credential writes retain their separate authority restrictions.

## 0.54.0 — 2026-10-09

### feat(coordinator): decide or park instead of asking in --afk sessions

#### What changed

Added a session-only `--afk` flag, reversible in-scope decision and founder-call parking rules, watch failure handling, compaction recovery and an AFK decision list in handovers. Documented invocation and covered the guidance with tests.

#### Why

An unattended coordinator must keep unblocked work moving without waiting for interactive answers. Founder-only calls remain gated on their affected issues.

#### Decisions

Followed #310’s founder decision: product and business choices park, and known watch exits get one restart. Under AFK mode, no coordinator decision (including mechanical rulings) answers an existing open founder question or authorize founder credential writes.

## 0.53.1 — 2026-10-09

### fix(coordinator): accept only in-session founder messages as authority for decided founder steps

#### What changed

Only the founder's own message in the current coordinator conversation authorizes a decided founder step. Tool text and GitHub authorship cannot supply authority. Recorded-only evidence receives the existing Founder notification asking for session confirmation, and decisions given before compaction require confirmation again afterward.

The existing permitted targets, write procedure and prohibitions stay unchanged. Guidance tests assert the new authority rule alongside the existing restrictions.

#### Why

Issue editors and lanes sharing the founder's login can forge decision headings. A tool result or compaction summary must not turn those headings into authority for credential writes.

#### Decisions

Implements the founder's 2026-10-09 decision in #308. Recorded decisions still answer decision gates and guide refinement; credential writes require session confirmation. The evidence checks the guidance text, not a live model's resistance to prompt injection.

## 0.53.0 — 2026-10-09

### feat(coordinator): run decided founder steps with the founder's gh login

#### What changed

The coordinator may run a command decided by the founder in the current coordinator session on the supervised repository, using the founder's gh login for a repository setting, ruleset, branch protection, or issue closure unavailable through issue-write. An issue-body founder heading alone does not authorize the write. Before execution, the coordinator records the session decision in the affected issue. It saves prior state locally, preserves unrelated fields, verifies the result, records the action in the affected issue, and reports it in the session.

A critical-path step the founder must still decide or perform receives one notification per session while the coordinator continues unblocked work.

#### Why

An already-decided command should not leave approved work blocked while the founder is away. Undecided actions and the other coordinator prohibitions still apply; uncertain writes escalate without retry or automatic rollback.

#### Decisions

The founder narrowed the authority rule to decisions given in the current coordinator session after Pair identified that editable issue headings can be forged. Authenticating recorded decisions remains follow-up #308.

## 0.52.1 — 2026-10-08

### fix(lanes): require a closing keyword in the launch prompt

#### What changed

The launch prompt requires `Closes #<issue>` in the PR body with the lane's own issue number and explains that `Refs #<issue>` does not link.

#### Why

Contract §7 requires a native closing link so Foreman can attach the PR to its issue. Stating the rule in the launch prompt gives every implementer skill the instruction.

## 0.52.0 — 2026-10-07

### feat(migrate): give created contract labels a description

#### What changed

Migrate and init give newly created fixed-name contract labels their prescribed descriptions. Dry-run steps show the description alongside the color. Area labels continue to have no description, and existing labels and renames retain their descriptions.

#### Why

Newly migrated trackers explain contract labels without the founder editing them by hand.

## 0.51.1 — 2026-10-07

### fix(watch): wake idle refinement when a closed issue releases the last stopped lane

#### What changed

Watch releases stopped lanes on closed issues from its occupied set after refreshing the snapshot. Releasing the last stopped lane wakes idle refinement once when refinable work exists, including an unchanged set. Quiet polls reuse the refreshed snapshot.

#### Why

The planner already frees these slots, but watch kept suppressing refinement until another event or coordinator restart. Open stopped lanes retain their slots, live running lanes retain their existing handling, and watch leaves ledger records unchanged.

### fix(cli): flush piped output before exiting

#### What changed

The CLI sets its exit status and lets Node flush stdout and stderr before exiting.
Offline tests cover piped JSON larger than 128 KiB and exit statuses 0, 1 and 2.

#### Why

Forcing an exit truncated large asynchronous pipe writes on macOS, leaving
coordinators and scripts with incomplete JSON.

## 0.51.0 — 2026-10-07

### feat(coordinator): recover the coordinator after compaction with an opt-in SessionStart hook

#### What changed

Added a read-only recovery-prompt command, packaged Claude Code session settings and a coordinator recovery playbook. Failed reads produce no partial prompt.

#### Why

An opted-in coordinator can reconcile after compaction without the founder invoking startup again. Recovery voids old dry runs and drafts, preserves watch restart gates and refuses duplicate live checks.

## 0.50.0 — 2026-10-07

### feat(planner): configure refinement ahead of free lane slots

#### What changed

Add optional `lanes.refine_ahead` (integer ≥ 0, default `1`) to the contract and plan JSON. The coordinator refines for free slots plus the remaining lookahead buffer, counting every non-admitted ready issue against that buffer. Setting `0` preserves the previous free-slot behavior.

#### Why

Keep a small buffer ready so the next lane can launch without waiting for refinement. Held ready issues bound the buffer without reducing refinement for free slots.

## 0.49.0 — 2026-10-07

### feat(journal): record lane end times and report occupancy

#### What changed

Record optional lane end times, clear them on reruns, and append successful refinement writes to a private local refine log. Add a read-only journal occupancy report for concurrency, completed durations, idle gaps, refinements and slot-limit plans.

#### Why

Make throughput constraints visible from local Foreman records without reading coordinator transcripts or GitHub history. Preserve ledger v1 and existing journal comparison compatibility.

## 0.48.0 — 2026-10-07

### docs(sweep): use the dev.vulcancode launchd label and document stopping the agent

#### What changed

The sweep launchd example uses `dev.vulcancode` consistently in the plist path, Label and bootstrap command. The section documents stopping, disabling, enabling and removing the agent, with a status check before stopping.

#### Why

The reverse-domain label matches vulcancode.dev. Stopping during a dispatch leaves an interrupted run with unknown cost, which consumes the weekly cap for seven days under the existing cost rule.

### docs(coordinator): investigate automatic coordinator session handoff

#### What changed

Added a design note comparing compaction, threshold hooks and an external supervisor, with access-dated primary sources for Claude Code and Codex. It defines a safe handoff boundary, watch ownership requirements, rule changes, cost limits and proposed follow-ups.

#### Why

Long-running coordinator sessions accumulate context. The founder wants to know whether automatic handoffs can reduce usage while preserving interactive supervision and in-flight work.

#### Decisions

The note recommends investigating native compaction with a bounded recovery prompt first. It remains a draft for discussion; no hooks, settings, supervisor, skill or CLI behavior change, and no follow-up issues are filed.

### feat(lanes): release a stopped lane's slot when its issue closes

#### What changed

Stopped lanes hold planner slots only while their issues are open. Running lanes still retain slots after closure. Plain `verify` can preview and record closed stopped lanes without merged PRs as abandoned in the ledger and journal, preserving their sessions, allocations and worktrees. Status drops these lanes; lanes and handover show the recorded abandonment.

#### Why

Closing a stopped lane's issue previously left its slot occupied indefinitely and required a manual ledger edit. The coordinator now uses a verify dry run followed by plain verify to record the release.

## 0.47.0 — 2026-10-03

### feat(lanes): schedule Pair's sweep from foreman.yml

#### What changed

Adds an optional sweep policy and macOS `foreman sweep --due` command. It schedules the installed Pair shadow sweep, respects control pause, interval and rolling spend, recovers interrupted dispatches, and reports policy and spend in status. Documents an hourly launchd user agent.

#### Why

Repositories can schedule bounded codebase sweeps with their own policy, without filing issues or sending sweep settings to implementer lanes.

#### Decisions

Unknown cost counts as the full weekly cap. Pair 0.29.0 or newer and a Claude alias are required. Claims and finalization hold short ledger locks; Pair runs outside them. Adopting a policy and loading launchd remain founder steps.

## 0.46.0 — 2026-10-02

### feat(coordinator): confirm a failed post-merge check with one rerun before filing

#### What changed

The coordinator confirms failed post-merge checks with a separately published rerun before filing or updating a Bug or Task. Confirmed failure bodies cite both attempts. A non-failed rerun follows the existing three-attempt inconclusive limit; an unconfirmed third failure is not filed.

#### Why

Apply the founder’s D2 filing gate to post-merge failures, including critical shared failures, while keeping immediate cleanup and recipe-refusal responses and existing blocked handling.

## 0.45.0 — 2026-10-02

### feat(planner): admit lanes editing different Markdown sections in parallel

#### What changed

Markdown section anchors now select text for lane freshness comparisons. The contract, README and drafting prompt describe section declarations, and tests pin parallel admission for different anchors.

#### Why

Lanes editing separate README sections can share a batch without whole-file freshness checks making their declarations stale.

#### Decisions

Contract version 2 and admission logic remain unchanged. Anchors compare by name, including parent and child anchors; missing or duplicate headings are unlocatable. Markdown paths share the existing ten-file contents cap.

## 0.44.1 — 2026-10-02

### fix(coordinator): keep a late-conflict hold quiet after a head push before stop

#### What changed

Watch and status suppress disarmed alerts while a lane remains stopped from its late-conflict hold, even if its PR head changed before stop. Notify refreshes the held marker to the open PR’s current head before recording the relaunch.

#### Why

A push between disarm and stop could leave a stale marker and raise an alert for a held lane that Foreman cannot re-arm. Refreshing on notify keeps recovery quiet until the lane pushes its rebase; later unrelated disarms still alert.

## 0.44.0 — 2026-10-02

### feat(refine): require a reason for an empty touches list

#### What changed

Refinement drafts must explicitly fill the touches footprint. An empty list needs a nonempty `Empty touches:` bullet in Choices made; apply and its dry run refuse drafts without it.

#### Why

The old empty template placeholder became a valid lane when the contract began accepting empty footprints, allowing an unfinished draft to evade overlap checks.

## 0.43.0 — 2026-10-02

### feat(coordinator): resolve late lane conflicts with armed PRs

#### What changed

The coordinator lets an armed lane land first and stops the other lane. When both PRs are armed, it disarms the later lane's PR before stopping and holding it. A new late-conflict disarm mode validates running lanes and persists a marker before the GitHub write. Matching PR heads suppress stuck-disarm alerts; the merged-dependency notice instructs the held lane to rebase, push and re-arm.

#### Why

Late conflicts between running lanes can be resolved without a founder escalation while preserving the hold and recovery instructions on GitHub.

## 0.42.0 — 2026-10-02

### feat(contract): accept an empty lane touches list

#### What changed

Contract 2 accepts an explicit `touches: []` for a lane that edits no file. The key remains required and empty-string entries remain invalid. Synthetic schema, lint, planner and refinement tests cover this footprint.

#### Why

Issue-body investigations can declare their actual footprint without placeholder file touches that block unrelated lanes.

#### Decisions

Keep contract version 2: this extension only accepts previously invalid blocks. Reads and resource admission rules remain unchanged. Refinement template safeguards are tracked separately in #274.

## 0.41.0 — 2026-10-02

### feat(coordinator): notify running lanes about changed assumptions

#### What changed

The coordinator bundles regression, ruling and merged-dependency notices once per lane per wake. Late semantic conflicts stop the later lane until its blocker merges; founder requests pause or continue lanes. Every stop and notify uses a dry run first, and stopped lanes retain their holds.

#### Why

Running lanes can adapt to changed assumptions before review or merge, without spending a recovery attempt or cancelling a pause.

## 0.40.0 — 2026-10-02

### feat(lanes): stop and notify sessions without spending attempts

#### What changed

Add `foreman stop` and `foreman notify`, with dry runs and JSON output. Stopped sessions keep their planner slots and allocations. Notices resume the recorded session, keep the attempt count, and use a separate per-attempt cap of three and collision-free archives. Status, lanes, handover and watch recognize stopped sessions.

#### Why

Coordinator notices and deliberate pauses are not failed attempts. They need a separate path from stuck-lane recovery.

#### Decisions

Keep local ledger version 1 with additive `stopped` and optional `notices` fields. Older Foreman versions reject a ledger containing a stopped lane. New attempts reset notices through `upsertLane`; notice deliveries update the existing attempt. Harness continuation is checked at runtime; tests use injected processes rather than real Codex or Claude sessions.

## 0.39.0 — 2026-10-02

### feat(skills): add a foreman-issue skill that files a contract-conforming issue on request

#### What changed

Add the packaged `foreman-issue` skill for Claude Code and Codex. It resolves context, reads fetched config and code, checks duplicates, previews and dry-runs a single draft issue, then files only after founder confirmation. Native relations and repairs use the same gates, and lint checks the new issue.

#### Why

Founder-requested issues should conform before reaching coordinator refinement, without forcing them into an unrelated milestone.

#### Decisions

Record the founder's option (a) in the design record and narrow the issue-driven boundary to permit single requested issues. The skill allows implicit invocation while keeping every write behind confirmation. Text tests cover the prescribed flow; live host selection and model adherence remain unproven until founder use.

## 0.38.0 — 2026-10-02

### feat(contract): make an issue's milestone optional

#### What changed

Open issues may have no milestone. Within a priority, the planner orders them after issues in an open milestone. Issue creation accepts an omitted milestone and validates a named milestone as open.

#### Why

Small unscheduled work no longer needs an unrelated release stage to pass lint.

#### Decisions

Contract version 2 stays the same because this removes a lint failure for previously nonconforming issues. The planner's existing null-last comparison is unchanged.

## 0.37.0 — 2026-10-02

### feat(coordinator): infer the repository and checkout from the working directory

#### What changed

Added a read-only `foreman context` command and made the coordinator skill resolve its repository and checkout before starting. The skill accepts explicit flags and the legacy positional form.

#### Why

The founder normally starts the coordinator inside the target checkout, so repeating its repository and path on every invocation adds unnecessary work.

#### Decisions

The default checkout is the main worktree, and the repository comes from its GitHub `origin`. Explicit checkout paths keep linked worktrees as given.

## 0.36.1 — 2026-10-01

### fix(checks): hand recipes an empty VERIFY_RUN_DIR

#### What changed

Create an empty run directory before launching a check. The synthetic recipe now creates its own state directory, and tests cover launch, missing evidence, and cleanup.

#### Why

Some recipes reject a nonempty run directory as a reused attempt. Pre-creating subdirectories blocked those recipes before they could launch.

#### Decisions

The runner keeps the recorded `run/evidence` path even when a recipe never creates it. Published blocked or failed results now report missing evidence instead of an empty-tree digest.

## 0.36.0 — 2026-10-01

### feat(coordinator): act on post-merge check results

#### What changed

The coordinator runs owed checks after verified merges and maps each result to a response. An open p0 Bug stops ordinary planner and queued admissions while allowing recovery work.

#### Why

Post-merge verification can now resolve without a human live-check item, while critical shared failures prevent new ordinary lanes from starting.

#### Decisions

The stop uses existing issue type, priority, hold and native relations; it adds no contract label or lint rule.

## 0.35.0 — 2026-10-01

### feat(checks): publish post-merge check results

#### What changed

`run-check --publish` posts an App-authored issue comment with the result and a content-addressed reference to retained evidence. Repeated publication updates that comment only when its content changes.

#### Why

The contract requires a durable GitHub result without turning verification into a merge or CI gate.

#### Decisions

Issue comments use existing App permissions and do not enter commit status checks. Published host identity is a stable hash alias.

## 0.34.0 — 2026-10-01

### feat(checks): run post-merge checks in shadow mode

#### What changed

Add `foreman run-check`, a deterministic recipe runner with isolated worktrees, local result and evidence records, crash recovery, and shadow status rows.

#### Why

A merged issue can now run its declared verification check without making that result a launch gate or changing GitHub state.

#### Decisions

Reject recipes that request powerful credentials until an execution boundary exists. Keep evidence and logs in the local state directory after cleanup. Synthetic repository tests cover outcomes, stale results, crash recovery, and process cleanup.

## 0.33.0 — 2026-10-01

### feat(supervision): choose stuck-lane retries from failure evidence

#### What changed

Resume evidence now includes lane phase, live descendant command activity, and PR check activity. The coordinator skill uses phase and archived attempt evidence to choose a retry or escalate a repeated cause.

#### Why

A long test or review can make no commit while still making progress. Distinct failures need distinct recovery steps, and repeated failures should expose the shared premise.

#### Decisions

Process start times are compared at whole-second resolution against the last JSONL event, as specified in the issue. The lane attempt limit and launch rules are unchanged.

## 0.32.0 — 2026-10-01

### feat(refine): ask drafters for an evidence plan and question classes

#### What changed

Refinement instructions ask for an evidence plan by work type and classify open technical questions. The coordinator rejects bug drafts without a baseline reproduction plan.

#### Why

Implementer lanes need specific proof of a change, while unresolved questions need a clear path before an issue is applied.

## 0.31.0 — 2026-10-01

### feat(lanes): tell dependent lanes what their merged blockers delivered

#### What changed

Launch prompts now point to merged PRs and decisions for closed local blockers. Cross-repository blockers appear by repository and number.

#### Why

Dependent lanes can find a blocker's delivered work without rediscovering its PR or copying issue bodies into the prompt.

#### Decisions

One batched lookup runs only for admitted lanes with closed local blockers. A failed lookup leaves a pointer to the blocker issue and does not prevent launch.

## 0.30.0 — 2026-10-01

### feat(contract): define automated post-merge verification

#### What changed

Define named `run_surface` checks and their post-merge result contract. Add a warning for legacy free text, a production environment allow-list key, and coordinator wording that leaves verification pending until a runner exists.

#### Why

Post-merge checks are Foreman's responsibility. A live check does not require a separate human item.

#### Decisions

Keep contract version 2 and accept legacy free text with a lint warning. Use `<recipe-dir>#<check-id>` for new references.

## 0.29.0 — 2026-10-01

### feat(issue-write): set spec, priority, area, type and milestone in edit mode

#### What changed

Existing issues can receive contract labels, an existing issue type and an open milestone through issue-write. The setup skill applies approved conformance rows through this command.

#### Why

Setup can complete approved tracker conformance without leaving these fields as founder steps.

#### Decisions

`spec: ready` remains reserved for refinement; `spec: draft` is the only spec value edit mode accepts.

## 0.28.0 — 2026-10-01

### feat(lanes): pass the implementer model and effort to lanes through the launcher file

#### What changed

Launch and resume add an optional implementer object to Pair's launcher file. Claude lanes update its resolved model from the session init event.

#### Why

Pair can attribute lane pull requests using the model and effort Foreman actually launched.

#### Decisions

The object is absent when no model is configured. Resume uses the ledger's recorded role and refreshes the resolved Claude model for each attempt.

## 0.27.1 — 2026-09-30

### docs(contract): document every foreman.yml key and config validation

#### What changed

Added a complete configuration key reference and validation guide to contract §2, with a test that catches undocumented schema properties. Linked the README and setup guide to the reference.

#### Why

Founders need one reliable place to check key types, defaults, effects, command readers, and how to validate a proposed config before committing it.

### chore(lanes): move foreman's Pair settings into .github/foreman.yml

#### What changed

Set this repository's lane implementer effort to medium in `.github/foreman.yml` and remove `.pair.json`.

#### Why

Foreman now accepts Pair settings in its repository config and passes them to its lanes.

#### Decisions

Keep the implementer model in the global Pair config. A manual Pair session outside Foreman now inherits effort from the global file.

## 0.27.0 — 2026-09-30

### feat(lanes)!: hand foreman's Pair settings to lanes through PAIR_LAUNCHER_FILE

#### What changed

Launch and resume atomically write a Pair launcher config file and pass its path to the lane. Init no longer writes `.pair.json`, and doctor judges the launcher values.

#### Why

Foreman must keep the Pair settings it selects ahead of repository and global Pair files throughout a lane's lifetime.

#### Decisions

The file lives with each lane's local artefacts and is archived with earlier attempts. Resume refreshes its config from the current default branch while preserving the lane's recorded CLI model and effort.

## 0.26.0 — 2026-09-30

### feat(pair): resolve repository Pair settings from foreman config

#### What changed

Added a `pair` layer to the repository contract and made it take precedence when Foreman resolves implementer settings. Lint reports conflicts with merge policy.

#### Why

A founder can set a repository's lane model and effort in `.github/foreman.yml` without maintaining a separate `.pair.json`.

#### Decisions

Foreman reads only the four Pair keys it uses. Other snake_case keys are accepted for the later lane handoff.

## 0.25.0 — 2026-09-30

### feat(setup): add interactive foreman-setup skill

#### What changed

Added the packaged setup skill and Codex metadata, its command-boundary tests, and the README and design decision for interactive onboarding.

#### Why

Founders need a guided path from doctor findings through a verified configuration PR and reviewed issue conformance.

#### Decisions

The skill uses issue-write for approved bodies and relations. Labels, type and milestone remain founder steps until #235 extends edit mode.

### test(init): remove the skill symlink with unlinkSync so the test passes on macOS

#### What changed

Remove the test's skill symlink with `unlinkSync`, leaving its existing assertions and order intact.

#### Why

On macOS with Node 24.12.0, `rmSync` throws `ERR_FS_EISDIR` for this symlink to a directory. `unlinkSync` removes the symlink itself.

## 0.24.0 — 2026-09-30

### feat(skills): add foreman skills install to link the packaged skills

#### What changed

Added a command that links packaged skills for Codex and Claude Code, with dry run, JSON output, stale-link repair and operator-owned path protection.

#### Why

Founders can make all skills available immediately after a global CLI install and keep them aligned with CLI upgrades.

#### Decisions

Kept init's existing single-host install behavior while sharing link creation and package path logic.

## 0.23.0 — 2026-09-30

### feat(lanes): start a queued launch within one watch poll of its blocker's merge

#### What changed

Launch can queue a reviewed dependent issue and cancel it. Watch can fire queued launches after a blocker's merged PR, fresh admission, main CI and reviewed-context checks. Lanes and status show the queue.

#### Why

A dependent lane can start on the merge poll without waiting for another coordinator turn.

#### Decisions

Queue records retain the coordinator's reviewed running lanes and open PRs. A later lane or unrelated PR holds the queue for another review.

## 0.22.1 — 2026-09-30

### fix(lanes): tell lanes to write the $FOREMAN_RESULT result file

#### What changed

Launch and resume prompts now give lanes one shared instruction to write the contract result file. `foreman lanes` reports the current attempt's result for stopped lanes in human and JSON output.

#### Why

The result path was set in the lane environment but never mentioned in the prompt, so lanes commonly exited without the file.

#### Decisions

Running lanes show `result: null` in JSON and no result suffix in human output because their result is not expected yet.

## 0.22.0 — 2026-09-30

### feat(coordinator): refine launchable candidates first and launch in the same wake

#### What changed

The plan orders refinable candidates that do not conflict with running work first. When slots are free, the coordinator can draft up to that many candidates in parallel and launch newly ready work in the same wake.

#### Why

Refining a candidate that cannot launch can leave a slot idle while other candidates are ready to refine. The same-wake launch removes the wait for another watch event after apply.

## 0.21.0 — 2026-09-30

### feat(supervision): match merged lane PRs by branch

#### What changed

Foreman uses the lane branch and a result-named PR when closing references have not appeared. It can close an open issue after validating its merged PR.

#### Why

GitHub can merge a PR before it links the PR to its issue, leaving finished lanes handed back and their issues open.

#### Decisions

The branch fallback uses a bounded same-repository PR window. The close action requires both `--close` and `--merged-pr`.

## 0.20.0 — 2026-09-30

### feat(init): open and verify the configuration PR

#### What changed

`foreman init --pr` previews or opens a configuration PR, verifies its files, and arms auto-merge after the contract gates pass.

#### Why

Founders can complete configuration setup without manual Git and PR steps.

#### Decisions

The setup branch is reused for an existing open PR and never overwritten on origin.

## 0.19.3 — 2026-09-30

### fix(init): apply reviewed label mappings during setup

#### What changed

`foreman init --mapping <file>` passes reviewed label renames, creates, and deletes to migration and checks the mapping's control issue against the effective config.

#### Why

Existing trackers can retain label assignments when adopting contract labels instead of creating conflicting labels that block a later rename.

### chore(lanes): run foreman's lanes at medium implementer effort

#### What changed

A repository `.pair.json` sets `implementer_effort` to `medium`. Foreman's own implementer lanes now launch at medium effort. The model and every other Pair setting still come from the global Pair config.

#### Why

The founder chose medium effort for this repository only. `.pair.json` is the only per-repository Pair override today.

#### Decisions

The file sets a single key, so every other setting stays with the global config.

## 0.19.2 — 2026-09-29

### fix(contract): keep CONTRACT.md links inside the contract package

#### What changed

Use repository URLs for the two CONTRACT.md links that leave `contract/`. Check that relative links stay inside that directory and repository URLs point to existing files.

#### Why

The contract's links should resolve in the repository, the published foreman package, and a future standalone contract package.

#### Decisions

Keep the link text and surrounding contract prose unchanged.

## 0.19.1 — 2026-09-29

### fix(package): ship the contract snapshot example that CONTRACT.md links to

#### What changed

Include `contract/examples/` in the published package and check that files linked within `contract/CONTRACT.md` are packed. Count example changes as release source.

#### Why

Snapshot producers need the linked synthetic example in the installed package, and future edits to shipped examples need a release.

#### Decisions

Only links that resolve inside `contract/` are covered. Links to `docs/` and `changes/` remain outside the published contract files.

## 0.19.0 — 2026-09-29

### feat(watch): wake the coordinator when the refinable set changes while idle

#### What changed

Watch now emits `refinable-changed` when the refinable set changes while no lane runs. The coordinator can also try the next untried candidate in the same wake when refinement ends without a tracker write.

#### Why

A hold or a failed draft could leave other refinable items idle until the founder spoke.

#### Decisions

Use the watch state diff for tracker changes and a per-wake continuation for no-write endings.

### feat(cli): report snapshot formats in foreman --version

#### What changed

The version command reports the supported snapshot format in human output and exposes it as `snapshotFormats` in JSON output.

#### Why

Snapshot writers can check format compatibility without inferring it from the package version or parsing lint errors.

## 0.18.2 — 2026-09-29

### fix(refine): say where apply writes a draft's Decisions

#### What changed

The human `refine --apply` preview now says that it omits the draft's `## Decisions` heading and appends its dated subsections to `## Choices made`. The coordinator skill describes the same placement.

#### Why

The old preview named `## Decisions` as a change without explaining where those subsections appeared in the written issue body.

## 0.18.1 — 2026-09-29

### fix(coordinator): say what to do for a merged PR without a lane

#### What changed

The `pr-merged` wake action now says to run `verify` for merged PRs that no ledger lane opened, then consider launch. The event-table test checks this wording.

#### Why

The coordinator needs an explicit action for founder or coordinator PRs without a Foreman lane.

#### Decisions

Keep the existing `verify` behavior and use the same verification path for every merged PR. Describe its possible local cleanup accurately, even when it leaves the ledger unchanged.

### fix(watch): re-alert review-blocked when a resumed lane exits again on the same head

#### What changed

Watch keys review-blocked alerts by PR, head, and exited lane attempt. A second exit after resume emits a new alert, while unchanged polls stay quiet.

#### Why

The previous PR and head key suppressed a new exit on the same head, leaving the coordinator without a new stuck-lane signal.

#### Decisions

Watch reads attempts from the existing ledger and keeps prior keys while the PR remains open. Older saved keys cause one alert on upgrade; no migration is needed.

## 0.18.0 — 2026-09-29

### fix(planner): keep release commits from making lane specs stale

#### What changed

Release-shaped changes to the root package version and changelog no longer make lane specs stale. Explicit reads or touches of `package.json#version` still become stale.

#### Why

Routine release commits made otherwise current lane specs require manual refreshes.

#### Decisions

Compare file contents without relying on commit metadata. Fetch text for release-managed files within the existing 10-file limit.

### feat(watch): alert when an exited lane's armed PR is blocked by review

#### What changed

Status reports a `review-blocked` alert and watch emits a `review-blocked` event for an exited lane with an armed PR blocked by review on its current head. The coordinator routes the event through its stuck-lane ladder.

#### Why

An exited lane can leave auto-merge armed after review fails, so waiting for a merge leaves the lane stuck.

#### Decisions

The alert and event are derived from each GitHub poll. Lane outcomes and the ledger's outcome values remain unchanged.

## 0.17.1 — 2026-09-29

### chore(ci): add Prettier and format the codebase

#### What changed

Added Prettier scripts and formatted the repository's code, documentation, configuration, and fixtures.

#### Why

Keep repository formatting consistent before each implementation is submitted.

#### Decisions

Use Prettier's default options and keep the format check separate from `pnpm check` and CI.

## 0.17.0 — 2026-09-29

### feat(contract): support cross-repository blocked-by dependencies

#### What changed
Snapshots record an external blocker's repository. Planning, state, lint, goal progress and issue-write handle cross-repository blocked-by relations.

#### Why
A follow-up can wait for work in another repository through a native GitHub relation.

#### Decisions
The optional repository field keeps snapshot format 1. External writes pass an issue URL to gh and change only the blocked issue in the target repository.

## 0.16.1 — 2026-09-29

### fix(refine): tell drafters that lane reads count toward admission

#### What changed
The drafting brief explains how declared reads affect lane admission and when a whole-path read overlaps a symbol-level touch.

#### Why
Drafters can list only the reads a lane depends on and avoid blocking parallel lanes needlessly.

### chore(ci): add Oxlint with its recommended defaults

#### What changed
Added a `pnpm lint:code` script using Oxlint's default rules for the TypeScript code and fixed its existing findings.

#### Why
Every implementer can now run the same code lint before submitting a PR.

#### Decisions
Kept code lint as a separate script from `pnpm check`, as specified in #189.

## 0.16.0 — 2026-09-29

### feat(contract): publish a versioned snapshot format for offline lint

#### What changed
Documented snapshot format 1 with a JSON Schema and synthetic example. Saved snapshots carry the version, and every `--snapshot` reader validates the same format with precise input errors.

#### Why
External tools can generate tracker snapshots for offline lint without depending on Foreman's internal TypeScript interface.

#### Decisions
Snapshot compatibility is independent of the tracker contract version. Unversioned snapshots are refused because no external writer has used them.

## 0.15.0 — 2026-09-29

### feat(planner): pause a goal with foreman: paused on its parent issue

#### What changed
Goal pauses withhold descendant launches and refinement, appear in plan, status and handover, and emit watch transitions.

#### Why
A founder's pause on one goal must be visible to every coordinator session without pausing other work.

#### Decisions
Reuse the repository pause label on parent issues and follow only open native parent chains.

## 0.14.0 — 2026-09-29

### feat(handover): scope the queue with goal selectors

#### What changed
Handover accepts plan's goal selectors and applies them to ready, refinable and founder queue items.

#### Why
Coordinators working under one goal need a focused Queue while retaining repository-wide operational state.

#### Decisions
The Queue heading and JSON shape remain unchanged; pause state remains repository-wide.

### fix(watch): replay lane exits that were saved but not emitted

#### What changed
Watch replays pending lane exits even when its saved baseline lists them, and waits for each output write before clearing the pending record.

#### Why
A watch restart or failed stdout write after saving the baseline could silently drop a recorded lane exit.

#### Decisions
The pending exit file tracks delivery. A process kill after a successful write but before clearing that file can repeat the event.

## 0.13.7 — 2026-09-29

### fix(planner): keep a running lane's slot after its issue closes

#### What changed
Plan, status, and launch count a ledger lane marked running after its issue closes. Plan attaches a matching open PR and its files to the running row. The explicit `--running` flag still accepts only open issues.

#### Why
The lane may still be finishing in its checkout after its PR merges. Its slot remains occupied until the ledger records its exit.

#### Decisions
Without an open PR, a closed issue's running lane holds a slot with an empty path and resource footprint.

## 0.13.6 — 2026-09-29

### fix(coordinator): verify a merged PR only after its lane exits

#### What changed
The `pr-merged` event waits for a running lane to exit before verifying its merged PR.

#### Why
The lane may still be fast-forwarding the checkout when the merge event arrives. Its `lane-exited` event verifies the PR once that work is done.

## 0.13.5 — 2026-09-29

### fix(cli): list each command's options in --help

#### What changed
Every command now prints its usage and accepted options on stdout for `--help`. Global help lists shared option lines once.

#### Why
Users could not discover a command's flags, including goal selectors, from that command's help.

#### Decisions
Each command continues to parse `--help` itself, preserving its existing argument handling. The shared help lines are reused by commands so their descriptions match global help.

## 0.13.4 — 2026-09-29

### fix(watch): hold pr-opened until GitHub links closing issues

#### What changed
Watch holds a newly seen unlinked PR for two further saved polls, then reports it with empty issues if GitHub has not linked them. A later empty-to-linked transition emits `pr-linked`.

#### Why
GitHub can index closing issue references after a PR opens, leaving the coordinator with a premature missing-link alert.

#### Decisions
Persist the remaining hold polls in `watch.json`; failed polls do not consume the hold. Keep all other PR alerts active during the hold.

## 0.13.3 — 2026-09-29

### fix(refine): show new sections once and report a dropped Open questions

#### What changed
The human apply preview shows a new section heading once as an added line. It also reports when an accepted Open questions section is omitted. JSON output includes a `dropped` list.

#### Why
The preview previously suggested a duplicate heading and did not disclose that `## Open questions` with `None.` would be dropped.

#### Decisions
Keep the merged issue body and section changes unchanged. Report the omitted section from the apply output after validation succeeds.

## 0.13.2 — 2026-09-29

### fix(watch): re-derive states after the first poll

#### What changed
Watch refreshes the snapshot after its first successful poll before saving issue states.

#### Why
An issue edited between startup and the first poll could otherwise leave stale states in the saved baseline and lose its change event.

#### Decisions
Keep the startup snapshot for the first poll's config, then fetch a fresh snapshot unconditionally after that poll.

## 0.13.1 — 2026-09-29

### fix(refine): refuse HTML-escaped drafts in refine --apply

#### What changed
Refuse drafts containing `&lt;`, `&gt;`, or `&amp;` outside code, including during dry runs. Tell the coordinator to unescape drafter output before applying it.

#### Why
Escaped placeholders copied from a drafter could otherwise be written verbatim into an issue body.

## 0.13.0 — 2026-09-29

### feat(contract)!: derive lane harness, model and effort from Pair's implementer role

#### What changed
Contract version 2 removes `implementer.harness`. Foreman reads Pair's implementer model and effort, derives the lane CLI, records those settings at launch, and uses the recorded settings on resume. Doctor reports the effective role and CLI. Init, schemas, fixtures, tests and setup guidance use version 2.

#### Why
Pair's implementer role is the source of lane model and effort settings. The tracker config no longer needs a separate harness choice.

#### Decisions
Migrate by setting `contract: 2`, deleting `implementer.harness`, and setting `implementer_model` in Pair config. An unset model uses Codex defaults. Existing ledger entries without a model or effort resume with their original CLI defaults.

## 0.12.2 — 2026-09-29

### docs(coordinator): state the 30-minute Monitor limit in the skill

#### What changed
The coordinator skill now sets the Claude Code Monitor timeout to 1800000 milliseconds and states its 30-minute cap.

#### Why
The previous instruction left the timeout value implicit, so coordinators could expect a longer Monitor and miss its expiry.

## 0.12.1 — 2026-09-29

### fix(refine): name the issue and repository in the drafting brief

#### What changed
Fill the issue number and repository into the first command of the refine drafting brief.

#### Why
The drafter can run the command as written without inferring its arguments from the JSON context.

#### Decisions
Keep the stored prompt static and substitute its named placeholders when building the brief.

## 0.12.0 — 2026-09-29

### feat(planner): report what plan --record recorded

#### What changed
`plan --record` now reports the timestamp, batch and absolute path of its journal entry in human and JSON output.

#### Why
The coordinator can confirm what was recorded without reading the local journal.

#### Decisions
The report is added only after the journal append succeeds. Plain plan output and the journal format remain unchanged.

## 0.11.0 — 2026-09-29

### feat(coordinator): scope launch, refine and resume to a goal

#### What changed
The coordinator forwards optional goal selectors to plan, launch, refine and resume. Each command checks goal membership before acting on an issue.

#### Why
An interactive coordinator can supervise one part of a tracker while its commands enforce that scope.

#### Decisions
Goals resolve fresh on each call. Repository-wide safety supervision remains unscoped.

## 0.10.3 — 2026-09-29

### fix(doctor): make the pair-config detail line readable

#### What changed
Show each judged Pair config key as its effective value, source, and Foreman expectation in a separate clause.

#### Why
The previous detail ran values and sources together, making the report look repeated.

## 0.10.2 — 2026-09-29

### fix(doctor): point the Pair fix at /pair:config

#### What changed
Doctor now names Pair's config command for Claude Code and Codex when the global Pair settings differ. The setup docs use the current reviewer setting names.

#### Why
Pair renamed its config command and reviewer settings; the previous fix directed users to a deprecated command.

## 0.10.1 — 2026-09-29

### fix(coordinator): clear needs: decision when recording the founder's answer

#### What changed
The coordinator now re-reads the issue after recording the founder's answer and removes `needs: decision` when the dated headings show no open decision remains.

#### Why
Contract §6.3 requires whoever records the answer to clear the decision gate so the issue can proceed.

#### Decisions
Only `needs: decision` is removed. The founder-controlled and person-only gates remain untouched.

## 0.10.0 — 2026-09-29

### feat(coordinator): write tracker issues through the Foreman App

#### What changed
Added `foreman issue-write` for coordinator body, gate, relation and issue creation writes. The coordinator skill now uses it for every direct tracker write.

#### Why
Coordinator tracker activity should be attributed to the Foreman App instead of the founder's GitHub login.

#### Decisions
The command uses one edit or create mode, validates labels locally, and reads the repository config before creation.

## 0.9.1 — 2026-09-29

### fix(handover): list only active lanes and nest queue lists

#### What changed
Show non-merged lanes and merged lanes whose issues remain open in handovers. Count historical merged lanes omitted from both Markdown and JSON output. Nest each Queue list under its label in Markdown.

#### Why
Long lane histories crowded coordinator handovers, and flat Queue lists rendered at the same level as their labels.

#### Decisions
Use snapshot issue openness to keep merged lanes awaiting verification, and retain all non-merged lanes regardless of issue state.

## 0.9.0 — 2026-09-29

### feat(handover): print the mechanical coordinator handover

#### What changed
Added a read-only handover command with Markdown and JSON output for repository, checkout, lane and queue state. The coordinator skill calls it when the founder requests a handover.

#### Why
A new coordinator session needs current mechanical state without someone reconstructing it by hand.

#### Decisions
The command reads the configured checkout without fetching and includes only lane thread IDs, never private transcript or report paths.

## 0.8.0 — 2026-09-29

### refactor(coordinator)!: delete the run command and its headless coordinator machinery

#### What changed
Removed `run`, its broker and session code, scoped invocation enforcement, and `issue-edit`. Status now reports current repository work without session or goal fields. Doctor accepts any installed Codex CLI. Kept plan goal selectors and the interactive coordinator skill.

#### Why
The founder starts an interactive coordinator session; the headless run path has no remaining caller.

#### Decisions
Existing private `run/` state is ignored rather than deleted. `ghWrite` retains stdin support for issue #139.

## 0.7.0 — 2026-09-29

### docs(coordinator): record the interactive coordinator decision

#### What changed
The design record now describes the interactive coordinator session, watch wakeups, and a generated mechanical handover. It records the founder's decision to delete the headless run path.

#### Why
The founder can give rulings and receive feedback in the session as work proceeds.

#### Decisions
`foreman-coordinator` is the only coordinator entry point. GitHub remains the backlog and durable decision record.

### feat(coordinator)!: make foreman-coordinator an interactive skill

#### What changed
Renamed the coordinator skill and made it supervise lanes in a founder-started interactive session, using current Foreman state and one background watch. Updated init, doctor, setup guidance, and skill tests.

#### Why
The founder can see progress and answer coordinator questions in the session, while issue decisions remain durable in GitHub.

#### Decisions
Kept the run command and its dedicated documentation for #135. Direct interactive gh issue writes use the founder login until #139.

## 0.6.2 — 2026-09-29

### fix(run): persist scoped results on startup shutdown

#### What changed
Scoped runs retain a fallback goal result before watch starts. Signal shutdown before the first brief now records the frozen targets and a stopped outcome, with unknown progress, null closure/verification fields and an explicit not-evaluated reason. Fresh brief evidence replaces the fallback as soon as it is available.

Both coordinator harnesses have deterministic synthetic coverage for an immediate watch-triggered startup abort and a shutdown after observing paused progress. The tests verify no coordinator starts and watch and lock cleanup complete.

Selected closed issues, from the initial snapshot or a supplementary selection read, are covered through result persistence and historical status JSON without a false open or completion claim.

#### Why
An early abort could previously omit goal-result.json. The paused-shutdown regression also depended on a short timer racing startup filesystem work.

#### Decisions
Keep watch ordering and existing exit statuses, completion, unresolved outcomes and safety supervision. The fallback records membership without new snapshot/ledger reads or claims of completion or verification.

## 0.6.1 — 2026-09-28

### fix(coordinator): preserve drafting child read failure diagnostics

#### What changed
Drafting child failures retain the first bounded, redacted broker reason and recognizable read operation instead of always reporting a missing initial brief read. Nonzero child read-command exits also reject a returned draft; git grep's normal no-match exit remains valid evidence. Parent command-refusal handling is unchanged.

Root-tree inspection accepts the single literal `git show <sha>:` operation. The refinement brief, child prompt, coordinator skill and README teach it and the exact supported `git log --oneline -n 20` history argv, with the existing credential filtering and read-only boundaries.

#### Why
A child could read its brief successfully, encounter a refused exploratory command, and return a draft. The wrapper discarded the real failure and made the coordinator diagnose the wrong operation.

#### Decisions
Any failed child broker call invalidates its draft for that episode, even if subsequent reads succeed. Report denied exploratory reads and their supported alternatives; genuinely unavailable required evidence ends refinement without a usable draft. Do not retry delegation or widen permissions.

Pair round 1 identified inherited API-key values missing from the new diagnostic redaction. Redact known API keys and configured provider environment/header credentials as well as the GitHub token and generated provider values, matching longer overlapping secrets first. Regression cases verify both turn failures and process stderr; they fail before this correction.

Validation uses synthetic event streams plus installed Codex with a loopback scripted Responses provider. The full parent broker obtains a realistic refinement brief, invokes its read-only drafting child, reads a synthetic issue and committed code/tests/root/history, and extracts a schema-valid draft through source and compiled brokers. Separate cases cover a denied command after the initial read, a missing initial read and an unavailable required file. No live model smoke test, paid model request or real tracker operation is included in these tests.

## 0.6.0 — 2026-09-28

### feat(run): show live operation progress

#### What changed
Human runs show bounded stderr progress from checkout and goal loading through coordinator verification, tool work, drafting/refinement, lane supervision, waiting, pause and shutdown. Interactive terminals animate one transient line with phase elapsed time, prioritizing a compact operation and clock before optional identifiers at narrow widths; redirected or unsupported terminals receive coalesced phase transitions. Durable logs remain readable. `--no-progress` retains summaries/errors, and JSON and dry-run output retain their existing format.

Deterministic regressions cover fake clocks/events/terminals, ongoing drafting, pause/resume, interleaved and partial logs, narrow/resized output, backpressure, bounded tracking, startup failure, completion, episode failures, timeout, SIGINT/SIGTERM and output suppression.

#### Why
Episode summaries alone made an active coordinator appear hung. Progress exposes confirmed local execution without opening private transcripts or changing scheduling.

#### Decisions
Use Node built-ins, ASCII fields and a four-frame-per-second disposable renderer. Project only fixed operation names and numeric session/issue identifiers from confirmed lifecycle/tool events. Claude delegation stays generic. Drafting does not inherit an issue identifier from a prior refine call because their association cannot be established from tool lifecycle alone. No polling, model requests, permission changes or failure reclassification.

Validation includes a synthetic PTY smoke check through the CLI with injected tracker/session events, ongoing drafting, interleaved durable stdout/stderr logs, a resize from 80 to 18 columns, and SIGTERM cleanup (exit 0). No real tracker or paid model is used; synthetic host events do not prove every host version emits the same fine-grained activity.

Pair round 1 identified that simple right truncation hid the operation and clock at 18 columns. The correction reserves their space before optional identifiers; the fake-terminal regression asserts `Drafting 02:14` remains visible at that width.

## 0.5.3 — 2026-09-28

### fix(coordinator): enable and verify the restricted Codex tool route

#### What changed
Enable Codex's code-mode host for coordinators and read-only drafting children. Exclude native namespaces from nested calls and keep never/read-only permissions, disabled shell/delegation and broker validation. Before paid work, exercise a broker brief read through the actual model-facing dispatcher using a local scripted Responses provider. Fail actionably when the host or route is unavailable, including missing bundled helpers. Retain failed-episode reporting and zero-exit detection.

#### Why
Codex 0.158.0's bundled GPT-6 and GPT-5.6 catalogs select `code_mode_only` even when the general code-mode feature is disabled. Foreman 0.5.2 disabled the host this route requires. Direct MCP discovery/calls passed without exercising that dispatcher.

#### Decisions
The local diagnostic uses bundled `gpt-6-sol` metadata and scripted Responses events, with isolated config/auth and no LLM, paid request or GitHub operation. Live model/provider/harness selection is preserved. Codex resolves its own bundled/sibling helper, including npm installations; Foreman does not require that helper on PATH or install anything. The registry check allows only Foreman's nested tools. The real runtime regression exposed native default-namespace helpers; exclude `functions` and `clock` from code mode rather than relying on prompts.

Validation: `pnpm check` and the opt-in `FOREMAN_CODEX_INTEGRATION=1 node --test test/codex-discovery.test.ts` with installed Codex 0.158.0. Synthetic streams reproduce the old disabled-host failure despite exit zero and cover GPT-6/GPT-5.6 routing, source/compiled coordinator/child reads and commands, unavailable native tools/imports, private reads, goal membership, child writes, missing broker capabilities, missing host and probe cleanup. CI runs the same integration regression. No live model smoke test or pilot tracker operation was performed.

## 0.5.2 — 2026-09-28

### fix(coordinator): verify broker startup and expose episode results

#### What changed
Codex receives the restricted coordinator configuration as explicit overrides, verifies its real MCP tool inventory and brief read before a turn, and must read the brief through the broker during its episode. Startup failures, broker failures and failed turns cannot pass merely because the process exits zero. Run and status expose bounded, token-redacted final summaries and failure reasons for both hosts. Older session records remain readable.

#### Why
Codex 0.158.0 ignores the selected profile when `exec --ignore-user-config` is supplied. The released invocation consequently skipped both the required broker and the profile's model/provider and permission settings. Configuration-text checks and doctor could not detect this.

#### Decisions
Keep user-config/rules isolation and the existing broker permission boundary. Supply settings explicitly, including to drafting children; remove unsupported `tools.view_image` and `agents.enabled` settings and retain their disabled feature equivalents. Preflight uses an ephemeral app-server thread with no model turn or tracker operation. Summaries are host final messages, not proof that an action succeeded; tool payloads and reasoning remain private. No live pilot run or paid model episode was performed.

#### Validation
`pnpm check` passes. `FOREMAN_CODEX_INTEGRATION=1 node --test test/codex-discovery.test.ts` exercises installed Codex 0.158.0 against source and compiled brokers: successful coordinator and child discovery/read, missing command/draft, failed brief read, and missing executable. The actual restricted exec argv refuses a missing required broker before a model turn. CI installs that exact CLI for the same local regression check. Synthetic session tests cover zero-exit failures, both hosts' summaries, split-token redaction, payload exclusion, startup cleanup, terminal/JSON output and status.

Pair round 1 found inherited MCP credentials in override argv and unrelated user config affecting the strict preflight. Omit unrelated MCP definitions, translate literal provider bearer/header credentials to environment-backed settings, and load the probe settings from a mode-0700 temporary home with a mode-0600 config. Keep the live invocation's original authentication home. Regression coverage includes synthetic secrets, a tolerated unrelated user setting, and probe-directory cleanup.

## 0.5.1 — 2026-09-28

### fix(run): validate scoped coordinator issue edits as one operation

#### What changed
Scoped Claude sessions deny direct issue edits and route them through `foreman issue-edit`, which accepts exactly one selected issue, literal stdin bodies, decision/human gates and native relation flags. It rejects extra targets, repository overrides, duplicate flags and unsafe input before any write, and supports a read-only dry run. Codex validates the same command route.

#### Why
GitHub's issue-edit command accepts multiple issue numbers. A Claude permission prefix naming a selected issue could therefore also admit an unselected issue later in its arguments.

#### Decisions
Keep whole-operation validation in Foreman code and preserve existing App-token routing. Unrestricted issue-edit permissions and repository-wide safety actions retain their behavior.

## 0.5.0 — 2026-09-28

### feat(planner): constrain runs to composable frozen goals

#### What changed
`run` and read-only `plan` accept issue type, priority, label, milestone, explicit issue and recursive hierarchy selectors, or a version 1 JSON AND/OR/NOT expression. A live run freezes the starting issue IDs, enforces them through fresh planning, refinement, launch and recovery, and reports completed, waiting or unresolved work. Briefs, status and recorded plans expose goal evidence.

#### Why
Operators can work through a chosen part of the existing GitHub backlog without absorbing new matches, silently admitting external dependencies or treating blocked work as finished.

#### Decisions
Repository contract version 1 stays unchanged. Selection is an invocation constraint; private intent records hold the normalized goal and target IDs. Full repository state remains available for ordering, admission and safety supervision. Hierarchy reads fail clearly on missing, cyclic, inconsistent or truncated information. Existing brief/journal fields remain compatible; goal data is optional.

## 0.4.0 — 2026-09-28

### feat(coordinator): support Codex with a restricted command broker

#### What changed
`run`, `init`, and `doctor` select a Codex or Claude coordinator independently of implementer lanes. One canonical skill supports literal brief paths and both hosts; Codex metadata makes invocation explicit-only. Setup installs/checks each host's user skill location.

Codex uses a required command broker with complete argv/option validation, restricted native capabilities, never-ask/read-only permissions, token redaction and one read-only drafting child. Existing session serialization, pause, recording and process-group shutdown are shared.

#### Why
Operators can run Codex coordinators and Codex implementer lanes without Claude Code, while preserving the coordinator's permission boundary.

#### Decisions
The founder authorized the command broker in #117 on 2026-09-28. Codex hooks and execpolicy rules are not treated as a default-deny tool allow-list. The broker executes authorized operations outside the coordinator sandbox; it never executes a shell program. Model/provider and reasoning defaults are retained in temporary private profiles. CLI 0.158.0 is the verified minimum; local probes and synthetic injected-spawner tests avoid paid episodes and real tracker writes.

## 0.3.1 — 2026-09-28

### fix(init): require the default-branch config for readiness

#### What changed
Init checks the effective checkout config and the default-branch config when they differ, labels each readiness report, and requires both to pass before exiting 0.

#### Why
A valid checkout file could previously hide an invalid or missing default-branch config from init's exit status.

#### Decisions
Checkout-first planning and the final effective-config doctor report remain as specified in #102. The extra branch report uses standalone doctor's checks and shares init's refreshed snapshot.

## 0.3.0 — 2026-09-28

### feat(init): write .pair.json and check pair's config agrees

#### What changed
Init writes the repository's Pair auto-merge and review identity settings to `.pair.json`. Doctor checks Pair's effective values and whether the local file is committed.

#### Why
Implementer lanes need Pair's merge method and review identity to agree with foreman so reviews and auto-merge work reliably.

#### Decisions
Foreman resolves only `auto_merge` and `post_as`; Pair continues to own reviewer model, effort, and harness.

## 0.2.0 — 2026-09-28

### feat(lanes): run lanes with Claude Code when configured

#### What changed
Launch, resume, doctor and lane reporting now support Claude Code when `implementer.harness` is `claude`. A wrapper captures the Claude report and preserves its exit status.

#### Why
Repositories can choose the implementer CLI that runs their issue lanes.

#### Decisions
Resume uses the harness recorded in the ledger, so a config change cannot switch an existing session to another CLI.

## 0.1.1 — 2026-09-28

### ci(config): require the Conventional PR title check

#### What changed
Foreman's own configuration now requires `Conventional PR title` alongside `Pair review` and `check`. The README lists all three checks for this repository.

#### Why
The title determines the release bump, so a title that fails validation must block the PR from merging.

### docs(readme): restructure around one-command installation

#### What changed
Moved the manual setup steps to `docs/setup.md`, made installation the README's first task, explained implementer and reviewer configuration, and grouped all command references. Updated doctor's setup pointers and the README command coverage test.

#### Why
Consumers need a short path to a working installation and accurate guidance on the current harness and Pair reviewer setup.

#### Decisions
Document Codex as the supported implementer today and link to the separate Claude lane and Pair config issues. Preserve the manual step numbers so doctor's fixes can point to them.

## 0.1.0 — 2026-09-28

### feat(lanes): resume stuck lanes in the same Codex thread

#### What changed
Add `foreman resume` with lane evidence, guarded process stopping, attempt archiving and a detached Codex resume. Document the coordinator's recovery ladder.

#### Why
Stuck lanes need a correction in their existing thread before a fresh launch or human escalation.

#### Decisions
Keep the three-attempt limit fixed. Preserve the previous result and report in archived attempt files so watchers read only the current attempt.

### feat(coordinator): add episodic foreman-run skill

#### What changed
Added a single-file coordinator skill, six synthetic version 1 briefs, and drift tests for its commands, sandbox rules, event table, and brief shape. Coordinator sessions can read lane artefacts but cannot start nested run, watch, or migrate commands.

#### Why
A short session can supervise one event batch from Foreman's durable state without carrying context between episodes.

#### Decisions
Kept the skill self-contained because the coordinator sandbox cannot read sibling skill files. The test reads command help and the canonical watch event list, so future command changes must update the skill deliberately.

### feat(refine): draft and apply lane specs just in time

#### What changed
Added a read-only drafting brief and reviewed apply and refresh commands for issue lane specs.

#### Why
The coordinator needs current main and neighboring lane context to refine issues without editing YAML by hand.

#### Decisions
Code owns base, timestamp, YAML serialization, validation and writes. The coordinator owns the content and any judgment that a stale spec is still valid.

### feat(status): derive repository status on demand

#### What changed
Added a read-only status command showing running lanes, ready and refinable counts, the founder queue, pause state, and current PR and main CI alerts. Shared PR alert thresholds with watch.

#### Why
The founder can inspect Foreman's current state without storing a second copy in the control issue or local state.

#### Decisions
Status takes its running order, counts, and pause state from the planner, and uses the snapshot timestamp for alert ages.

### feat(supervision): add foreman project-sync

#### What changed
Added a project board projection command, pure status planner, paginated Projects v2 reader, mutation helpers, offline tests and command guide.

#### Why
The board can now show Foreman's derived issue state while GitHub issues and the local lane ledger remain the inputs.

#### Decisions
Status is written for each planned item on every run. Archived items and open issues without derived state are skipped. A saved snapshot is accepted only for a dry run.

### fix(supervision): pr-opened payload, main-head refresh and fast-forward notice

#### What changed
`watch` includes closing issues, branch, head and auto-merge state in `pr-opened`, and refreshes its snapshot after a default-branch head change. `verify` fast-forwards only when its default-branch checkout is behind the remote-tracking ref.

#### Why
The coordinator needs the PR details without an extra request, and must refresh derived states after a direct push. Equal checkouts should not report or attempt a fast-forward.

#### Decisions
The PR fields come from the existing watch poll. A dry-run verify uses the last-fetched remote-tracking ref.

### feat(contract): record issue changes in PR fragments

#### What changed
The control issue holds only the pause label. The migration template now explains that role. The contract derives status and the founder queue on demand, and asks issue-closing PRs to include a change fragment. Lint warns when an open, linked PR has no fragment.

#### Why
Fragments put change history under version control in the same review as the work, while the pause switch remains available through a GitHub label.

#### Decisions
The warning checks for a Markdown file directly under `changes/`; it does not validate the branch-derived name or document format.

### refactor(run): reuse status's founder queue and plan.paused in the brief

#### What changed
The version 1 run brief now takes `paused` from its plan and builds `founder_queue` with status's shared function.

#### Why
Run and status should derive these values from the same sources so their output cannot drift.

### feat(planner): hold lanes that failed at the attempt limit

#### What changed
Live plans and coordinator briefs hold ready issues with failed lane records. Launch refuses them unless `--retry-failed` is used after the ruling.

#### Why
Resume marks a lane failed at the attempt limit. Without this hold, an ungated issue can be admitted again before the coordinator escalates it.

#### Decisions
The hold is a planner input from the local ledger. A live retry writes a new running record and preserves the attempt count.

### feat(status): show the last foreman run session

#### What changed
Status reads the last run session record, shows it in human and JSON output, and alerts on failed or timed out sessions.

#### Why
A failed coordinator session should be visible to the founder without reading run stderr.

#### Decisions
Missing or malformed last records display as no session; the reader does not repair records or write local state.

### feat(coordinator): refine refinable items in foreman-run episodes

#### What changed
The coordinator skill now takes one refinable item after its launch pass, refreshes a harmless stale spec or drafts and applies a reviewed spec, and escalates founder decisions.

#### Why
Draft and stale specs can progress during ordinary run episodes without delaying ready work.

#### Decisions
An empty launch batch continues to refinement. A refresh skips drafting when the existing choices still hold.

### feat(planner): stale path#symbol entries only when the symbol changed

#### What changed
Compare top-level declaration text for symbol-level lane entries when checking freshness. Bound live contents reads to 10 changed files per lane base, and use the same rule in refine.

#### Why
Edits to unrelated declarations in a shared file should not send a lane spec back to refinement.

#### Decisions
An absent symbol at both commits stays fresh. Missing or unreadable file text uses the existing whole-file rule.

### fix(refine): write new Foreman blocks in block-style YAML

#### What changed
New Foreman sections written by `refine --apply` use block-style YAML. A regression test checks the exact block with a long run surface.

#### Why
The empty YAML flow map used for a missing section made the entire new lane appear on one line.

#### Decisions
Clear the flow setting only when the issue has no existing Foreman fence, leaving existing block formatting and comments alone.

### fix(coordinator): use single literal Bash calls in run sessions

#### What changed
The coordinator skill directs each Foreman, gh, and git command to run in its own Bash call with literal arguments. It also directs lane checks through Foreman and GitHub state instead of process inspection. Its test checks the rules and rejects shell operators in prescribed command spans.

#### Why
Chained commands and shell variables do not match the run session's allow-list, causing permission denials before the coordinator retries separately.

The first live startup after the initial merge also denied a `ps` call made to inspect a lane PID. Process inspection is outside the same allow-list.

### fix(refine): write repaired Foreman fences in block-style YAML

#### What changed
Repaired empty or malformed Foreman fences now use block-style YAML. A regression test checks exact output with and without a recoverable date gate.

#### Why
The salvage path started from an empty flow map when it found no date gates, so it wrote the entire repaired lane on one line.

#### Decisions
Clear the root flow setting only for new or salvaged documents. Valid existing fences retain their formatting and comments.

### docs(lanes): reserve live checks for the coordinator

#### What changed
The implementer lane note assigns live `run_surface` checks to the coordinator after merge and forbids lanes from starting live Foreman coordinator commands or Claude coordinator sessions. It allows tests and dry runs against synthetic or injected repositories, and directs lanes to describe needed live checks in the PR.

#### Why
A lane ran `foreman run` while checking its own work, taking the coordinator's run lock and potentially launching other lanes or writing through the app.

### fix(coordinator): run read-only git from the checkout

#### What changed
The coordinator skill now directs read-only git calls to run from its checkout without `-C`. The skill test guards that rule and rejects other prescribed `git -C` calls.

#### Why
The coordinator's built-in read-only git commands run in the checkout, while its allow-list permits `-C` only for the exact fetch command.

### fix(run): tolerate a torn last session line at startup

#### What changed
Run history now uses the shared tolerant session reader. A torn final line leaves the next brief's `last_session` null.

#### Why
An interrupted append to `sessions.jsonl` previously made every later run fail while reading history.

#### Decisions
The regression test uses injected run dependencies to reach startup history without starting a coordinator session.

### fix(refine): use sandbox-safe Git reads in coordinator prompts

#### What changed
The coordinator skill and refinement drafting prompt now give Git read commands accepted by the session sandbox, including a way to list a committed directory and search for a flag-shaped phrase. A regression test guards both instruction files against unsupported Git commands.

#### Why
The first live refining episode logged permission denials for tree listing and Git reads invoked with unsupported arguments.

### test(ci): make pnpm check deterministic under load

#### What changed
Made run-loop pause and abort tests schedule their events relative to preparation and session start. Isolated the freshness mock's content log per snapshot invocation.

#### Why
Slow filesystem preparation could let the old timers fire before the test reached the behavior under test. A 422 fetch could also leave a parallel mock child writing to the shared content log after the next test step removed it.

#### Decisions
Forced delays reproduced both run-loop races before the fix and passed after it. The concurrent ledger writer's 200-run stress loop had no failure, so its timeout remains unchanged.

### fix(run): skip stopped-session investigation and use fixed-string searches

#### What changed
The coordinator skips investigation after a normal stopped session. Failed and timed-out session investigation reads only bounded run logs and counts denials with fixed strings. The coordinator and drafter use fixed-string git searches and directory paths.

#### Why
Regex searches, shell globs, and a read outside the allowed directories caused permission denials during a refining episode.

#### Decisions
Keep the run command's session permissions unchanged. The coordinator will check the next live refining episode after merge.

### docs(readme): make the README the central reference

#### What changed

Moved setup, architecture, App identity, and all command guides into the README. Added command-section coverage in the CLI test and removed the superseded pages.

#### Why

An outside reader can learn what foreman does and how to use it from one entry point.

#### Decisions

Documented the current source checkout workflow; packaging remains tracked by #100.

### feat(package): publish foreman to GitHub Packages with automatic releases

#### What changed
Added a compiled package, CLI version output, contract version diagnostics, signed release automation, a PR-title gate, and install and release documentation.

#### Why
Teams need a versioned install that works without a foreman source checkout.

#### Decisions
Use the founder's private GitHub Packages channel. Build JavaScript only for packaging and keep the source CLI build-free for development. Release only when shipped content changes, with the first release at 0.1.0.

### feat(init): set up a repository in one command

#### What changed
Added a dry-run-first init command that plans and applies contract labels, a control issue, checkout config, and the coordinator skill link, then runs doctor.

#### Why
New users can complete the automatable repository setup steps with one command and see the remaining human actions.

#### Decisions
Init reuses migrate's gate and App writes, and leaves repository settings and committing the generated config to the operator.

### feat(doctor): check a repository's setup and list the human steps

#### What changed
Added a read-only doctor command that checks machine tools, App identity, checkout origin and repository prerequisites, with ordered human and JSON reports.

#### Why
Operators can see every setup problem and who can fix it before running foreman.

#### Decisions
Doctor reuses repository lint findings for setup checks and treats unknown checks as blocking readiness.

