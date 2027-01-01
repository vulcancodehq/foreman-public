# 0005 — Autonomous workflow publication

Status: **implemented and verified** · 2026-12-31 · [Step 0 sandbox checks](#8-step-0-sandbox-verification) verified 2026-12-31; live Tier 3 `workflow-publication` E2E verified 2027-01-01 on `v0.343.0`

Supersedes: the sentence "Workflow changes become founder work" in [design record 0003](0003-lane-reviewer-and-broker-isolation.md#3-chosen-shape) (D4), only for autonomous Foreman modes on a host that opts in through root-owned `relayd.json` and a dedicated `workflow_app`. The rest of D4 stands, and the sentence still governs every other host.

Sources:

- Founder decision, 2026-12-31: create a separate `workflow_app`; `lanes_app` and `control_plane_app` keep no `workflows` permission. Autonomous sessions should handle routine workflow edits end to end without weakening Foreman's security boundaries.
- Foreman source and the 20 most recent commits touching `.github/workflows`, read at `e2ea354`.
- [Design record 0003](0003-lane-reviewer-and-broker-isolation.md), the [isolation guide](../isolation.md), [unattended hosts](../unattended.md) and [contract §6](../../contract/CONTRACT.md).

## 1. Question and limits

How can an autonomous session publish a routine edit to `.github/workflows/*` without founder action, while no lane holds workflow authority and no lane-authored workflow definition runs before approval and merge?

Today such work stops. `lanes_app` has no `workflows` permission, `foreman-relayd` and `pair push` refuse the paths, and refinement warns with `workflow-founder-push`. Those defaults remain. This design covers two modes:

- **Auto-merge hosts:** `foreman-coordinator --afk`, where a PR lands without human approval once its required checks pass.
- **PR-only hosts:** `foreman-coordinatord` with host-wide `pr_only`, where the founder merges every PR.

It does not delegate rulesets, runner groups, App installations, secrets or environments. Those stay founder-owned.

## 2. What the code showed

Of the 20 sampled commits, 12 touched only `ci.yml` or `tracker.yml`, and 3 only added binaries to `build-binaries.yml` and `release-binaries.yml`. None touched `pr-title.yml` or `pr-body.yml`. The sample measures merged changes, not stalled lanes, and does not establish how many would qualify for Tier 1. The classifier will be measured offline against the same diffs.

Three threats shape the design:

1. **Execution before merge.** Pushing a same-repository branch with `on: pull_request`, an unfiltered `on: push` or `create` can run its unreviewed YAML at once. `workflow_dispatch` can do the same for an actor with `actions: write`.
2. **Unscoped or hijacked lanes.** An ordinary lane PR can edit `.github/foreman.yml` and merge with no human approval. Repository configuration therefore cannot be the ceiling on workflow authority; only root-owned host configuration can.
3. **Escalation after merge inside a mixed file.** `ci.yml` holds both unprivileged jobs and `mirror-ci`, which reads a push token. Top-level keys apply to every job, so adding `BASH_ENV` or `NODE_OPTIONS` to a top-level `env` would affect `mirror-ci` without touching its job node.

## 3. Chosen shape

### 3.1 A dedicated App with Relay-only tokens

`foreman-brokerd` gains an optional `workflow_app` with its own App ID and private key. Only `PeerRole::Relay` may request its tokens. Lanes may not, and neither may `PeerRole::Founder`, the role of `foremand`. Every other peer role is refused too.

`lanes_app` and `control_plane_app` remain permanently workflow-incapable on GitHub. A defect in the relay's path checks therefore still meets a GitHub refusal when it forwards a lane token.

Implementation assumes `workflow_app` carries `{contents: write, workflows: write, pull_requests: write}`. The last permission lets the relay arm or merge a Tier 1 PR if GitHub rejects the other Apps as merge actors for workflow changes. `foremand` never receives that token: it asks for a landing through the founder-peer RPC `relay.workflow_land`, which classifies and lands one exact `expectedHeadOid`.

### 3.2 Host-only policy and launch-pinned grants

The allowlist lives only in the optional `workflows` block of root-owned `relayd.json`: explicit Tier 1, Tier 2 and denied paths per repository, with deny taking precedence, plus allowed hosted runner labels. There is no global wildcard, and enabling the block without path lists is refused. Version 1 has no `workflows:` section in `.github/foreman.yml`.

At launch, `foremand` intersects the issue's pinned `touches` with host policy and produces a `Vec<WorkflowFileGrant>`, each entry naming one exact file and its tier. The grants are stored on the `lanes` row in the launch transaction and carried in the lane capability.

Resume reads the stored grants and never recomputes them from the live issue body. Each mint also intersects them with current host policy and readiness, so authority can shrink after launch but never grow.

### 3.3 A narrow commit RPC and a static gatekeeper

`relay.workflow_commit` is the only publication path. It accepts:

- the lane's own issue branch, never `pr-pictures`;
- only granted `.github/workflows/*` files, with no deletions or duplicates in Phase A;
- a required `expected_head_oid`.

`relay.graphql` keeps its unconditional workflow refusal. For a mixed change, `pair push` publishes a code commit through `relay.graphql`, then a workflow commit chained to the returned object ID.

Before requesting a token, the relay parses the complete staged file and compares it with the live default-branch version. The gatekeeper has three parts.

**Parser agreement.** A strict YAML subset prevents Foreman and GitHub from reading the same bytes differently. It caps files at 128 KiB of valid UTF-8 and refuses control and bidirectional characters, multiple documents, anchors, aliases, merge keys, tags, case-insensitive duplicate keys, YAML 1.1 boolean top-level keys and unknown top-level keys.

**Triggers.** Allowed triggers are:

- `push`, with `branches: [<default_branch>]` as its only ref filter. The name is literal, with no glob. `branches-ignore`, `tags` and `tags-ignore` are refused, even beside a valid `branches` filter;
- `workflow_dispatch` and `schedule`;
- an existing, unchanged `pull_request_target`, never a newly added one. A checkout `ref` in that workflow must not reference `pull_request.head` or `github.event`.

Everything else is refused, including `pull_request`, unfiltered `push`, `create`, `workflow_call`, and any unknown trigger or trigger given as an expression. The key must be the literal `on`. `release-binaries.yml` declares `workflow_call`, so it stays founder work in Phase A.

Together with the [external invariants](#7-mandatory-external-invariants), the trigger rule guarantees zero pre-merge execution of lane-authored workflow definitions.

**Tiers.** A job is locked when it references `secrets`, inherits secrets, names an `environment` or holds any `write` permission. A workflow-level `write` permission or secret-bearing `env` locks every job.

| Tier   | Requirements beyond the parser and trigger rules                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Tier 1 | An existing file granted and host-allowed for Tier 1. Locked jobs are structurally identical, and if any job is locked, so are all top-level keys except `jobs`. `on` is unchanged. Changed jobs reference no secrets, widen no permissions and drop no restrictive `permissions`. No `environment` is added or changed. Every `runs-on` meets the runner rule below. Added or changed actions are pinned to a full commit SHA. No job takes the name `Pair review` or `Conventional PR title`. |
| Tier 2 | A file granted and host-allowed for Tier 2, on a host whose `pr_only` policy is true. A founder merges it.                                                                                                                                                                                                                                                                                                                                                                                      |

**Tier 1 runners.** Each `runs-on` must be one of:

- a literal label in the host's `allowed_hosted_runners`;
- a byte-identical copy of a non-matrix `runs-on` expression already in the base file;
- an unchanged `runs-on` expression, containing `${{`, on the same existing job. If it references `matrix`, the job's `strategy` must be unchanged too, because a new matrix value would select a different runner.

A literal `runs-on` must always be in `allowed_hosted_runners`, even when it is unchanged on an existing job. A matrix `runs-on` expression on an added job is always refused, even if the base file contains the same text.

### 3.4 One landing boundary and a stronger review

Every PR gets one of four verdicts for an exact head commit:

| Verdict             | Meaning                                                             | Automated landing                  |
| ------------------- | ------------------------------------------------------------------- | ---------------------------------- |
| `NoWorkflowChanges` | The complete changed-file list has no workflow path                 | Existing checks apply              |
| `Tier1Eligible`     | Every workflow change passes Tier 1                                 | Allowed after required checks pass |
| `FounderHold`       | At least one workflow change needs a founder                        | Refused                            |
| `Unknown`           | The file list, a blob or the comparison is incomplete or unreadable | Refused                            |

Both daemons enforce the verdict, because either can start a merge:

- `foreman-relayd` checks `enablePullRequestAutoMerge` and every `gh pr merge` except a plain disarm.
- `foremand` checks `change_auto_merge_while`, the re-arm preview and the confirmation of an already armed PR, using the founder-peer RPC `relay.classify_workflow_pr`.

The relay guard is unconditional. It applies even when `workflows` is disabled, so a host that shares `lanes_app` cannot land a PR that another host holds. `pr_only` takes precedence over every positive verdict.

`Pair review` also changes for these PRs. The reviewer receives a workflow security checklist covering script injection, `pull_request_target` checkouts, secret leakage, weakened gates, runner changes and action pinning. An optional `workflow_panel` in the reviewer's root-owned configuration requires additional reviewers to approve the same comparison. The static gate and the review are independent: neither can waive the other.

## 4. Phases

| Change             | Auto-merge host                             | Host-wide `pr_only` host                   |
| ------------------ | ------------------------------------------- | ------------------------------------------ |
| Tier 1, Phase A    | Push, review and auto-merge without founder | Push and review, then the existing handoff |
| Tier 2, Phase A    | Push refused; founder publishes             | Push and review, then the existing handoff |
| Mixed-mode, Tier 2 | Phase B: per-PR hold on an auto-merge host  | Not needed                                 |
| Neither tier       | Push refused; founder publishes             | Push refused; founder publishes            |

Mixed-mode Tier 2 needs disarming around each push and a founder handoff for a single PR. It waits for refusal counts and held-PR ages that show a need. Those measurements record reasons and paths, never credentials or file contents.

## 5. Alternatives rejected

| Alternative                                             | Reason for rejection                                                                                                                               |
| ------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| Grant `workflows` to `lanes_app` or `control_plane_app` | Removes GitHub's independent refusal and widens every token those Apps issue, on every host that shares them.                                      |
| Let `foremand` request workflow tokens                  | Adds a second holder and a landing path outside the relay's classification.                                                                        |
| Put the allowlist in `.github/foreman.yml`              | A lane could widen its own authority through an ordinary PR.                                                                                       |
| Accept workflow paths in `relay.graphql`                | One document can hold several mutations and also reach `pr-pictures`. A typed request is easier to bound and keeps the existing refusal absolute.  |
| Rely on `Pair review` alone                             | The review runs after the push, so it cannot prevent execution at push time. A mistaken verdict would also be the only control on privileged jobs. |
| Lock only privileged job nodes                          | Top-level `env`, `defaults` and `permissions` change those jobs without editing them.                                                              |
| Support Tier 2 on auto-merge hosts now                  | Adds arming and handoff states before evidence shows they are needed.                                                                              |

## 6. Residual risks

Accepted for Phase A:

- **`main` can move after classification.** If `main` changes the same job between arming and merge, the merged file can differ from the classified pair. Git reports overlapping text conflicts, but separate edits to one job can combine cleanly.
- **Scripts called by privileged jobs are ordinary code.** `mirror-ci` runs `scripts/mirror-ci.ts`, which a reviewed non-workflow PR can already change. Locking the YAML job does not lock its script, and this design does not widen that path.
- **Merged Tier 1 jobs run on trusted runners.** With no human approval, a malicious or mistaken review verdict can still land an unprivileged job. Existing runner isolation limits what it reaches.
- **The relay becomes more sensitive.** A compromised relay could request workflow tokens for repositories where `workflow_app` is installed. Its separate account, the broker's repository scope and the App's minimal installation limit the effect.

## 7. Mandatory external invariants

The static guarantee depends on GitHub settings that Foreman cannot fully prove. The founder verifies them before activation and after any change to Apps, rulesets or runners:

- `workflow_app` has zero ruleset bypass and is installed only on enrolled repositories.
- `Pair review` stays required and pinned to the reviewer App, and `Conventional PR title` stays required.
- Runner groups restrict execution to selected trusted default-branch workflows.
- `lanes_app` has neither `actions: write` nor `workflows`. The broker can be configured to issue `actions`, so doctor must flag that combination when workflow publication is enabled. The relay must keep refusing workflow dispatch.
- `control_plane_app` has no `workflows` permission.

## 8. Step 0 sandbox verification

Five live checks on `vulcancodehq/foreman-sandbox` gate enabling `workflows` in any production `relayd.json`. They do not gate merging the default-off implementation. The founder runs them and records the date, outcome and any permission change here.

- [x] Does auto-merge armed by `lanes_app` succeed on a PR that edits `.github/workflows/*`?
- [x] Does `mergePullRequest` by `control_plane_app` succeed on the same PR?
- [x] After `workflow_app` commits a workflow file to a branch, can `lanes_app` still use `createCommitOnBranch` there for non-workflow files only?
- [x] If GitHub refuses auto-merge by `lanes_app`, does the PR stay armed, or does GitHub disarm it and emit an event?
- [x] If `workflow_app` must arm or merge, what is the smallest permission set GitHub accepts for arming and for immediate merge?

**Results (2026-12-31, `vulcancodehq/foreman-sandbox`, zero ruleset bypass + `required_signatures` active):**

- **Mixed commits on one branch (check 3):** `workflow_app` (`contents: write`, `workflows: write`) published a GitHub-signed workflow commit via `createCommitOnBranch`. Subsequent non-workflow commits on the same branch succeeded with both a downscoped `{contents: write}` App token and a `repo`-only OAuth token without `workflow` scope, while modifying the workflow file with either non-workflow token returned `FORBIDDEN`.
- **Arming and immediate merge permissions (check 5):** Both `enablePullRequestAutoMerge` and immediate `mergePullRequest` on a workflow PR returned `FORBIDDEN` for `{pull_requests: write}` and `{workflows: write, pull_requests: write}`, and succeeded for `{contents: write, pull_requests: write}` and `{contents: write, workflows: write, pull_requests: write}` (with valid merge commit signatures under a `required_signatures` ruleset with zero bypass actors). No change to `workflow_app`'s `{contents: write, workflows: write, pull_requests: write}` permission set is needed.
- **Non-workflow merge actors (checks 1, 2, 4):** Both a downscoped `{contents: write, pull_requests: write}` App token (synchronous `mergePullRequest`) and a `repo`-only OAuth token without `workflow` scope (sync merge and async auto-merge) merged workflow PRs on GitHub without refusal, confirming that GitHub does not reliably block workflow PR merges for workflow-incapable tokens and validating Foreman's unconditional relay + `foremand` landing guards and routing of all `Tier1Eligible` landings through `workflow_app` (`relay.workflow_land` and `guard_lane_landing`).
- **End-to-end verification (2027-01-01):** Live Tier 3 `workflow-publication` suite on `vulcancodehq/foreman-sandbox` passed all 13 assertions against `v0.343.0` (covering `foreman doctor`, launch-pinned Tier 1 grants, locked-job and ungranted refusals, mixed `pair push`, `# Workflow security checklist` review, lane `gh pr merge --auto --squash` + `pair land --park-armed` auto-merge, `foreman rearm` via `relay.workflow_land`, and `FounderHold` refusal).

The assumed permission set and Relay-only `relay.workflow_land` work whether or not GitHub rejects the other Apps as merge actors. If a result contradicts another part of this design, update this record before activation.

## 9. Rollout and rollback

Every stage ships default-off:

1. **Inert readers (PR 2).** Add the capability field, the broker's `workflow_app` support and one append-only `lanes` migration. An empty grant list is omitted from the capability, so ordinary lanes keep the same wire format.
2. **Classifier and review.** Add the pure gatekeeper, tested offline against historical diffs and adversarial files, and the enhanced review.
3. **Relay and `pair push`.** Add the typed RPCs and the unconditional landing guard.
4. **`foremand` and doctor.** Mint and persist grants, apply the landing verdict and report readiness.
5. **Activation.** Complete Step 0 and the external audit, then enable `workflows` per host.

Capability readers reject unknown fields. `foremand` therefore mints a non-empty grant only when every configured sidecar reports `workflow_claims_supported: true` and the broker reports `workflow_app` ready for that repository. `RELAY_POLICY_VERSION` stays `1`, with additive defaulted fields, so a PR-only host with an older `foremand` does not refuse launches.

Before Tier 2 is enabled or re-enabled on a PR-only host, every host holding `lanes_app` for that repository must run a relay with the unconditional landing guard.

To roll back:

1. Disable `workflows` in `relayd.json`. This stops new grants and workflow commits while the landing guard stays active.
2. Let active workflow attempts finish, or stop and revoke them.
3. Restore compatible `brokerd.json`, `relayd.json` and `reviewerd.json` files before downgrading binaries, because older versions reject unknown keys.
4. Never downgrade `foremand` below the PR 2 release once its migration is applied. The store refuses a database with an unknown migration, which makes PR 2 the oldest supported rollback target.

Downgrading any relay below stage 3 also removes its landing guard, so that host could land a Tier 2 PR published by another. Before step 3 of such a downgrade, for every repository the relay serves:

1. Disable Tier 2 publication on **all** hosts that share `lanes_app`, not only the host being downgraded.
2. Let active Tier 2 attempts on those hosts finish, or stop and revoke them.
3. Land or close every held workflow PR.

Keep Tier 2 disabled on all of those hosts until every relay sharing `lanes_app` again runs a release with the landing guard. This is the same condition as for first enabling Tier 2.
