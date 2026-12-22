# Using the idea-to-backlog v0 draft

This guide is for a private, bounded trial of the draft skills. Start with
[develop-product](../../skills/develop-product/SKILL.md) for a guided route from an
idea, or enter [shape-product](../../skills/shape-product/SKILL.md),
[plan-release](../../skills/plan-release/SKILL.md), or
[publish-backlog](../../skills/publish-backlog/SKILL.md) directly. A direct Plan
entry can use an existing specification without repeating Shape. The guided
package includes its own copies of all three stages and the publisher helper;
each direct package also works when copied alone. Follow the skill instructions
for readiness, changed answers, and authorization at each boundary.

## Stages and evidence

The guided map is **Shape → Plan → Preview and semantic review → Apply → Verify →
Release**. It stops after Preview and semantic review by default. Agreement is
needed to move from Shape to Plan and from Plan to Preview. Apply, Verify, and
Release each require a separate explicit founder instruction naming the target
repository. A previous instruction, preview report, or receipt does not grant
the next action.

| Stage                       | Output or check                                                                                          | What it establishes                                                                                                                                                       |
| --------------------------- | -------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Shape                       | A founder-named planning home with `specification.md`                                                    | Recorded vision, first-release and later scope, requirements, examples, decisions, evidence, and open questions; it is not customer validation.                           |
| Plan                        | `plans/<batch-key>/release-plan.md` and `plans/<batch-key>/manifest.json`                                | Requirement coverage, enabling items, gates, native relations, and a proposed batch tied to the exact specification revision. It does not create issues.                  |
| Preview and semantic review | Offline fixture or read-only live preview, then a reviewed JSON report saved at a **founder-named path** | Structural and Foreman checks plus a human check of product meaning, acceptance lines, scope, gates, dependencies, and overlap. An offline report cannot authorize Apply. |
| Apply                       | Held GitHub issues and a private receipt                                                                 | A new batch was created with staging holds; native relations and release are still pending.                                                                               |
| Verify                      | Read-back of native parents and blockers, plus live full-repository lint                                 | The held batch's graph and current tracker state were checked.                                                                                                            |
| Release                     | Removal of only publisher-owned staging holds after verification                                         | The batch leaves publisher staging; human, decision, approval, date, and draft gates still apply.                                                                         |

The planning home is the product repository or directory named by the founder,
not automatically this skill repository. The default private receipt path is
`$XDG_STATE_HOME/publish-backlog/<owner>/<repo>/<batch-key>/` when
`XDG_STATE_HOME` is absolute, otherwise
`~/.local/state/publish-backlog/<owner>/<repo>/<batch-key>/`; owner and repo are
lowercase. A supplied `--state-dir` replaces that directory. Keep the reviewed
live report and receipt out of version control. A receipt records a prior
attempt, not the current GitHub state.

Shape can make an optional `ux/Q-00N-<slug>.html`, `.svg`, or `.md` wireframe or
prototype when a recorded open question needs one. A self-contained clickable
prototype can show states for a founder walkthrough. If rendering is unavailable,
the agent can inspect and describe the artifact in text while recording that it
was not rendered or clicked. Founder agreement with a prototype records an
intended behavior in the specification; it is not customer validation or
production code. See [UX artifact rules](../../skills/shape-product/references/ux-artifacts.md).

## Capabilities and limits

| Capability                                             | Needed for                                     | If missing                                                                                                                            |
| ------------------------------------------------------ | ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| File read and write access to the named planning home  | Shape and Plan artifacts, saved preview report | The agent cannot persist or resume the handoff. Plan also needs exact-byte SHA-256 or a matching Git revision to finalize a manifest. |
| Research or browsing when a fact needs it              | Evidence for product and platform choices      | Mark the fact `research needed`, its affected requirements, and the missing capability; do not invent an answer.                      |
| Rendering or browser interaction                       | Visual walkthrough of an optional UX artifact  | Record `not rendered/not clicked`; textual inspection does not prove interaction.                                                     |
| Node.js 22 or newer                                    | Publisher helper                               | Preview and publication commands cannot run. Foreman itself has its own, newer Node.js requirement.                                   |
| Authenticated `gh` read access to the named repository | Live preview                                   | Only an offline synthetic preview is possible; target setup, references, and overlaps remain unverified.                              |
| Authenticated `gh` write access                        | Apply, Verify, Release                         | No live publication or relation and hold mutations can proceed.                                                                       |
| Compatible Foreman CLI                                 | Projected and live lint                        | No successful publisher preview or publication claim; install or supply a compatible CLI separately.                                  |

The helper runs `foreman --version --json` once and requires Foreman **0.61.0**
or later, contract **2** and snapshot format **1**. These values come from
[the publisher adapter](../../skills/publish-backlog/scripts/lib/foreman.mjs).
The helper accepts `--foreman <bin>` and `--gh <bin>` to name executables. It
does not install either one.

## Commands and recovery

The helper's [usage string](../../skills/publish-backlog/scripts/publish-backlog.mjs)
accepts `preview --manifest <file> --planning-home <dir>` with exactly one of
`--snapshot <file>` or `--repository <owner/name>`. Live preview can additionally
use `--save-snapshot <file>` or `--reviewed <report.json>`. Apply, Verify, and
Release accept `--state-dir <dir>`; a receipt-aware live preview after Apply
requires it, even when the batch used the default state directory. All modes
accept `--foreman <bin>`, `--gh <bin>`, and `--json`.
Run the standalone
helper at `skills/publish-backlog/scripts/publish-backlog.mjs`, or the embedded
helper at `skills/develop-product/stages/publish-backlog/scripts/publish-backlog.mjs`
inside a copied package. Use an absolute helper path from any working directory.

After a founder has named a real repository and a planning home, substitute its
actual values in these **live** command shapes. Save the JSON result of the
first live preview, check its product meaning, and use that report as `--reviewed`
only after the semantic review.
The target repository must match the manifest; the helper never infers it from
the working directory. These lines describe the interface, not a command to run
against the synthetic examples below.

```sh
publisher="/absolute/path/to/copied/publish-backlog/scripts/publish-backlog.mjs"
planning_home="/absolute/path/to/founder-named/planning-home"
manifest="$planning_home/plans/<batch-key>/manifest.json"
repository="owner/name"
reviewed_report="/founder-named/private/path/reviewed-preview.json"
state_dir="/absolute/private/state-directory-for-this-batch"
node "$publisher" preview --manifest "$manifest" --planning-home "$planning_home" --repository "$repository" --json > "$reviewed_report"
node "$publisher" apply --manifest "$manifest" --planning-home "$planning_home" --repository "$repository" --reviewed "$reviewed_report" --state-dir "$state_dir" --json
node "$publisher" verify --manifest "$manifest" --planning-home "$planning_home" --repository "$repository" --reviewed "$reviewed_report" --state-dir "$state_dir" --json
node "$publisher" release --manifest "$manifest" --planning-home "$planning_home" --repository "$repository" --reviewed "$reviewed_report" --state-dir "$state_dir" --json
```

The first live preview has no receipt and must omit `--state-dir`. The example
uses a custom private state directory for Apply and reuses it for every later
batch action. To use the default state path, omit `--state-dir` from Apply,
Verify, and Release. A later receipt-aware preview still needs `--state-dir`:
set `state_dir` to the default receipt directory shown above, with lowercase
owner and repo, and pass it as in the recovery example. A normal live preview
without this option treats the batch's issues as existing work. Never place the
state directory inside a Git work tree.

Exit **0** means the requested check or action succeeded; **1** means invalid,
stale, refused, or lint errors; **2** means CLI usage error; **3** means a required
capability or complete read is unavailable; **4** means publication stopped after
progress and needs retry or reconciliation. A preview exit 0 establishes
structural validity, not semantic or product approval.

Apply creates only a new bounded batch, or resumes its own partly created batch.
It does not edit, migrate, or re-parent existing issues. Conflicting markers,
human edits, unexpected relations, and uncertain ownership stop writes for
reconciliation rather than being overwritten. One publisher per batch is
supported with a **local** lock; there is no remote lock or atomic multi-issue
transaction. Keep the receipt and inspect remote issues when an action stops.
For changed live facts after Apply, perform a receipt-aware, read-only preview,
review its changed facts and meaning, save a new reviewed report, and use that
report with Verify or Release:

```sh
refreshed_report="/founder-named/private/path/refreshed-preview.json"
node "$publisher" preview --manifest "$manifest" --planning-home "$planning_home" --repository "$repository" --state-dir "$state_dir" --json > "$refreshed_report"
```

The [recovery](../../skills/publish-backlog/references/apply-recovery.md) and
[verification](../../skills/publish-backlog/references/verify-release.md)
instructions govern retries. Do not edit the report or receipt to force a
match. No stage runs `foreman init`, starts a coordinator, or marks a lane ready.

## Synthetic walkthrough: guided entry and direct Plan

These two contract examples are **placeholders that must never be applied**.
They use synthetic snapshots, not a live target. Copying the package checks that
it can run without its sibling skill folders. The checkout's `develop-product`
has no `stages/`; distribution generation embeds them, so the setup embeds them
into a scratch copy with the generator's own function before copying each
package alone. From `packages/workflow`, the following setup and four offline
preview commands are executable as written:

```sh
repo_root=$(pwd)
demo_home=$(mktemp -d)
mkdir -p "$demo_home/planning" "$demo_home/packages" "$demo_home/embedded"
cp -R docs/contracts/examples/mobile docs/contracts/examples/web-b2b "$demo_home/planning/"
cp -R skills/. "$demo_home/embedded/"
node --input-type=module -e 'const { embedStages } = await import(process.argv[1]); embedStages(process.argv[2]);' "$repo_root/../../scripts/distribution/stages.ts" "$demo_home/embedded"
cp -R "$demo_home/embedded/publish-backlog" "$demo_home/embedded/develop-product" "$demo_home/packages/"
foreman_bin=$(command -v foreman)
node "$demo_home/packages/develop-product/stages/publish-backlog/scripts/publish-backlog.mjs" preview --manifest "$demo_home/planning/mobile/manifest.json" --planning-home "$demo_home/planning" --snapshot "$repo_root/tests/publish-backlog/fixtures/mobile-snapshot.json" --foreman "$foreman_bin" --json
node "$demo_home/packages/publish-backlog/scripts/publish-backlog.mjs" preview --manifest "$demo_home/planning/mobile/manifest.json" --planning-home "$demo_home/planning" --snapshot "$repo_root/tests/publish-backlog/fixtures/mobile-snapshot.json" --foreman "$foreman_bin" --json
node "$demo_home/packages/develop-product/stages/publish-backlog/scripts/publish-backlog.mjs" preview --manifest "$demo_home/planning/web-b2b/manifest.json" --planning-home "$demo_home/planning" --snapshot "$repo_root/tests/publish-backlog/fixtures/web-b2b-snapshot.json" --foreman "$foreman_bin" --json
node "$demo_home/packages/publish-backlog/scripts/publish-backlog.mjs" preview --manifest "$demo_home/planning/web-b2b/manifest.json" --planning-home "$demo_home/planning" --snapshot "$repo_root/tests/publish-backlog/fixtures/web-b2b-snapshot.json" --foreman "$foreman_bin" --json
```

The expected result for each command with compatible Foreman is exit **0**,
`status: "ok"`, and no Foreman lint findings. `foreman_bin` must name a
compatible installed CLI. The repository's `fake-foreman.mjs` fixture can
exercise helper wiring in a test environment, but cannot establish real Foreman
compatibility. The copied example specifications and manifests are linked at
[mobile](../../docs/contracts/examples/mobile/specification.md) and
[web/B2B](../../docs/contracts/examples/web-b2b/specification.md); the snapshots
are [mobile](../../tests/publish-backlog/fixtures/mobile-snapshot.json) and
[web/B2B](../../tests/publish-backlog/fixtures/web-b2b-snapshot.json).

For the guided mobile route, Shape records the Pocket Log specification, Plan
proposes the first-release manifest, and Preview reads the synthetic mobile
snapshot. For direct Plan entry, use the existing Team Schedule specification;
its proposed manifest references an already existing, fictional #42, which
the synthetic web snapshot supplies. The table traces the manifests to the
specifications' required outcomes. It is a manual acceptance trace, not a
product test.

| Case    | Requirement or reason            | Proposed item and acceptance                                                                                                   |
| ------- | -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| Mobile  | REQ-001 offline entries          | `offline-log`: save Trailhead in airplane mode, restart, and recover a failed save.                                            |
| Mobile  | REQ-002 optional purchase        | `purchase`: decline without losing logging, restore after reinstall, retry store errors; Q-001 is a decision gate.             |
| Mobile  | REQ-003 store delivery           | `store-submission`: a person records submission result or rejection; `needs: human`.                                           |
| Mobile  | REQ-004 later; REQ-005 withdrawn | No release-1 item; the dispositions stay visible in the specification and plan.                                                |
| Mobile  | Enabling work                    | `local-storage` has its own verifiable storage outcome and is consumed by `offline-log`; `release` is a grouping Epic.         |
| Web/B2B | REQ-001 appointments             | `appointments`: same-tenant visibility, cross-tenant denial, duplicate conflict.                                               |
| Web/B2B | REQ-002 membership               | `membership`: admin grant and removal, non-admin denial, former-member read denial.                                            |
| Web/B2B | REQ-003 live verification        | `live-check`: a person records isolation and access-change results, including failures; `needs: human` and a date gate.        |
| Web/B2B | REQ-004 later                    | No release-1 item.                                                                                                             |
| Web/B2B | Enabling work                    | `tenant-model` has its own isolation outcome and is consumed by `appointments` and `membership`; `release` is a grouping Epic. |

Both manifests use a native release Epic as parent of their leaves. Mobile
`offline-log` is blocked by `local-storage`; `store-submission` by `purchase`
and `offline-log`. Web `appointments` and `membership` are blocked by
`tenant-model`; `live-check` is blocked by both and by existing issue **#42**.
That issue exists only in the synthetic snapshot. A real target owner must
confirm any existing prerequisite before publication. See the
[contract trace](../../docs/contracts/examples/README.md) for the exact
`Done when` excerpts.

Apply, Verify, and Release were **not run against any repository** for these
examples. [The workflow end-to-end test](../../tests/workflow/end-to-end.test.mjs)
uses the real publisher entry point in copied packages with an in-memory GitHub
adapter; it exercises held creation, native relations, recovery, and release
without proving live permissions, remote concurrency, or a founder decision.

## Scope after Foreman setup

Scope selection belongs **after** the founder's separate Foreman initialization
and repository checks. The [v0 design record](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/docs/prds/idea-to-backlog-v0.md)
anchors the first implementation run on [implementation epic #17](https://github.com/vulcancodehq/skills/issues/17),
with human acceptance outside that subtree. Foreman [#119](https://github.com/vulcancodehq/foreman/issues/119)
is released in 0.19.2. Its [documented selector](https://github.com/vulcancodehq/foreman#goal-selectors)
can preview native descendants with a read-only `foreman plan
vulcancodehq/skills --under 17 --json` after setup, and can constrain the
coordinator invocation with `--under 17`. The root Epic is an anchor, not an
implicit implementation target. Check the selected issue IDs before live work.

Foreman fixes starting membership at run startup. Later matching issues and
newly attached descendants do not enter that run. A blocker outside the goal
remains a blocker and is reported, but is not pulled into the goal. To include
newly discovered work or an outside prerequisite, deliberately choose a new
goal and start a new run after the present run ends; do not assume the active
goal expands. Full-repository lint and safety checks still apply. This guide
does not perform `init`, start a coordinator, or select the founder's live run.

## Evidence and acceptance

The [bounded develop-product case](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/develop-product/README.md),
[v0 conversation report](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/develop-product/v0-conversations/README.md),
[its evaluation](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/develop-product/v0-conversations/evaluation.md),
and [direct Plan evaluation](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/plan-release/evaluation.md) record the
actual synthetic observations and limits. The conversation evaluation originally
named [#61](https://github.com/vulcancodehq/skills/issues/61),
[#62](https://github.com/vulcancodehq/skills/issues/62), and
[#65](https://github.com/vulcancodehq/skills/issues/65) as findings that blocked
relying on the draft for founder acceptance, and tracked
[#63](https://github.com/vulcancodehq/skills/issues/63) as non-blocking. All four
are now closed with fixes: the [#61 deferred-intent rerun](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/develop-product/61-council-report-rerun/README.md),
[#62 answer-boundary rerun](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/develop-product/62-answer-boundary-rerun/README.md),
[#63 UX artifact revision](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/develop-product/63-ux-artifact-revision/README.md),
and [#65 acceptance-dependency trace](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/develop-product/65-acceptance-dependency-trace/README.md)
record the new case evidence. The direct Plan evaluation initially recorded
[#53](https://github.com/vulcancodehq/skills/issues/53) as open; it is also
closed, with its fix recorded under
[Re-entry question alignment, #53, 2026-09-30](https://github.com/vulcancodehq/skills/blob/317bef74108a7f957865d0b6dfc747d9166d2185/cases/plan-release/evaluation.md#re-entry-question-alignment-53-2026-09-30).

These reruns are fresh scripted or synthetic exercises and leave the frozen #28
outputs unchanged; they are not founder or customer validation. Separate
founder-owned real-idea and live-publication acceptance under
[release epic #16](https://github.com/vulcancodehq/skills/issues/16) remains
pending in [#30](https://github.com/vulcancodehq/skills/issues/30) and
[#31](https://github.com/vulcancodehq/skills/issues/31).
These reports are implementation evidence, not a validated release.
