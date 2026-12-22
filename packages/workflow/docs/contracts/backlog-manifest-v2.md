# Backlog manifest version 2

The JSON manifest declares intended publication, not progress. All keys use
`snake_case`. Every field listed as required must be present; unknown keys at
every level are rejected. `version: 2` is the only supported version. The
[preview helper](../../skills/publish-backlog/SKILL.md) validates it against the
source specification and either a supplied tracker snapshot or a read-only view
of the target repository. Publication requires Foreman 0.61.0 or later, the
first release that reads identified decision headings.

## Top level

| Field              | Type              | Rule                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| ------------------ | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `version`          | integer, required | Exactly `2`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `repository`       | string, required  | Target `owner/name`; references cannot cross repositories.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `foreman_contract` | integer, required | Exactly `2`, checked against target `.github/foreman.yml`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `batch`            | object, required  | Exactly `key` and `title` strings. Key follows identity rule below.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `source`           | object, required  | Exactly `specification` and `revision` strings. Path is within the planning home; revision defaults to `sha256:` plus 64 lowercase hex digits of the exact final specification bytes, after permitted edits. A founder-requested 40-hex Git commit is optional only if reachable from the default branch remote-tracking ref of the planning home's repository and its specification bytes match; the planner checks local evidence without fetching or asking for confirmation. Before merge, or with failed or missing evidence, use the hash and record why in Handoff. |
| `milestones`       | array, required   | Objects with required `title` and optional `description` strings; titles unique. Each declared title already exists open or is created by apply. Preview reports which; titles match target `milestones.pattern` if configured.                                                                                                                                                                                                                                                                                                                                            |
| `open_questions`   | array, required   | Objects with `id`, `summary`, `requirements` and `owner`, plus `delegation` on coordinator questions only; `requirements` is an array of `REQ-` IDs. Mirrors consequential unresolved questions at the source revision.                                                                                                                                                                                                                                                                                                                                                    |
| `delegations`      | array, required   | Founder delegation intent, possibly empty; see [questions and delegation intent](#questions-and-delegation-intent).                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `items`            | array, required   | Objects described below; keys unique within the batch.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |

Batch and item keys match `^[a-z0-9]+(?:-[a-z0-9]+)*$` and have at most 64
characters. Titles never establish identity. Once applied, a batch key binds to
its canonical manifest digest; a changed manifest needs a new batch key in v0.

## Items

| Field          | Type                          | Rule                                                                                                                                                                                                                                                       |
| -------------- | ----------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `key`, `title` | strings, required             | Stable key and human title.                                                                                                                                                                                                                                |
| `type`         | string, required              | Native issue type; Foreman contract 2 needs Task, Bug, Feature and Epic available.                                                                                                                                                                         |
| `labels`       | string array, required        | Full label names. At least one target `area:`; exactly one `priority:` on agent/human leaves; agent leaves carry exactly one `spec: draft`. `spec: ready` is rejected. Human work carries `needs: human`; intentional `foreman: hold` persists at release. |
| `milestone`    | string, required on non-Epics | Exact title declared in `milestones`; optional on Epics.                                                                                                                                                                                                   |
| `body`         | string, required              | Foreman body sections for the issue class, including task-list acceptance on leaves; also `## Requirements` listing IDs and source path/revision. The IDs must equal `requirements`.                                                                       |
| `requirements` | string array, required        | Machine-readable `REQ-` IDs. May be empty only with a nonempty `enabling` rationale for a foundation or investigation item. Every release requirement needs actual issue acceptance coverage.                                                              |
| `enabling`     | string, optional              | Justifies an item without direct requirement coverage.                                                                                                                                                                                                     |
| `parent`       | string, optional              | Key of an item in this batch only. No existing-issue reparenting.                                                                                                                                                                                          |
| `blocked_by`   | array, optional               | Each entry has exactly one form: `{"key":"batch-item-key"}` or `{"issue":123}`. Existing issue numbers refer to the same repository and are read-only. All references resolve and the resulting native blocked-by graph is acyclic.                        |
| `questions`    | string array, optional        | Consequential `Q-` IDs from `open_questions` affecting the item.                                                                                                                                                                                           |

An item whose requirements overlap an open question must list that question.
It must also carry `needs: decision` and that question's identified
`Decision needed` heading, or be blocked by a batch item or explicitly numbered
existing issue that hosts the question; see
[issue bodies and gates](#issue-bodies-and-gates). The question reference and
gate are both required; silently executable work is rejected. The planner
verifies the question-bearing blocker in the batch or current tracker.

The optional `## Foreman` YAML body block may contain only `not_before` and
`deadline` in a proposed item. A `lane` block, `touches`, `reads`, `resources`,
`run_surface`, or migration allocation is rejected. Foreman alone writes lane
refinement. Do not encode derived readiness or task status as labels.

Before publication, review both directions of coverage: each accepted
`release-1` requirement has a verifying `Done when` line, and every item serves
such a requirement or has a justified `enabling` outcome. Check that human work,
integration, gates, and dependencies match the intended release. Structural
validity alone cannot establish product correctness.

## Questions and delegation intent

Each `open_questions` entry has `id`, `summary`, `requirements`, and required
`owner`: `founder`, `coordinator`, or `investigation`. Only coordinator questions
must carry `delegation`, naming a `D-NNN` in the required `delegations` array.
This array may be empty. Each entry has exactly `decision`, `summary`, non-empty
`actions`, and optional `grant` (a lowercase kebab slug of at most 64 characters).
Actions are acceptance-change, design-approval, design-adoption, visual-qa-override, pr-closure, implementation-choice, product-choice, issue-intake, organization-issue-intake, issue-closure,
issue-closure-not-planned, issue-reclassification, recovery-followup and
scope-amendment, retry-extension, main-revert, production-measurement and staged-verification. Product, external, spend and credential actions are reserved for
the founder.

The specification's Open questions table has `ID`, `Affected requirements`,
`Consequential`, `Owner`, and `Options and recommendation`. Each manifest question
must match one consequential (`yes`) row and its owner. Coordinator owners read
`coordinator (within D-NNN)` and match the delegation. Each delegation names one
Decisions row with `Decider` = `founder`; its `Rationale` contains
`Delegates: implementation-choice, ...` listing every declared action. The
manifest cannot widen the founder's recorded bounds.

`grant` references a trusted runtime grant only. Preview reports
`{decision, actions, grant, authority: "not granted by publication"}` for each
delegation, plus a human-readable line. Publication never reads or writes
`authority.json`, never runs `foreman authority`, and never creates authority.

## Issue bodies and gates

Newly authored bodies start with `## Goal`, immediately followed by a nonempty `## Why`, then the remaining sections for their class, including grouping Epics, agent, foundation, investigation and human leaves. Goal states the concise intended outcome. Why explains the current friction, who it affects and the reason to address it. Write Why as one nonempty short paragraph of natural prose with good flow, no semicolons, no dashes and no bullet lists. Use concrete supplied context without invented benefits, generic claims or unnecessary implementation detail. Why supplements `enabling` and Requirements without replacing either. This is an authoring convention, not a manifest validator or tracker lint requirement. Existing issues, historical manifests and applied batches remain unchanged.

For each question hosted in the item's own body, carry exactly one heading; number it by its position in the item's `questions` array:

```md
## Decision needed, YYYY-MM-DD (Q1; founder; source: specification.md#Q-001)
```

Number local questions Q1, Q2, ...; preserve the planning ID and source path.
Owners match the manifest. No unidentified Decision needed headings are allowed.
Every question-bearing issue keeps `needs: decision`. An issue carrying that
label must have an identified question. A requirement affected by a question
must carry its ID and either its own gate or a question-bearing blocker.
Existing blockers must be OPEN, carry `needs: decision`, and carry an identified
question with the exact source path and planning question ID.

For coordinator questions carry each distinct delegation once, numbered D1,
D2, ... in first-use order:

```md
## Decision, YYYY-MM-DD (founder; D1; source: specification.md#D-002): Delegate storage implementation choices
```

Use the manifest delegation summary. These decisions have no `answers` or
`supersedes` tokens; they answer nothing. No published decision may contain those
tokens. Bodies cannot contain `<!-- foreman-decide:`, `Authority: grant `, or
`Authority: founder in session`. Only Foreman decide with real session authority
or a trusted grant may answer a question later.

Product or preference calls become founder-owned `needs: decision` questions.
`needs: human` is for human actions: launch, spend, accounts, store submission,
outward or irreversible steps, and checks needing unavailable credentials or
targets. A human leaf can also carry a question, with its own decision gate.

A dependent item still lists affected question IDs in `questions`, but may rely
solely on a question-bearing batch or existing-issue blocker. It then omits its
own question and delegation headings and its own `needs: decision` label. The
blocker hosts the identified question and keeps the gate; resolving that question
unblocks dependent work without duplicate questions. Mixed local and blocked
questions keep their original positions for local Q numbering.

## Publication identity

Publication uses receipt_version 1, content digests and `publish-backlog:v1`
markers; these version the publication format, not the manifest.
Apply, verify and release revalidate the manifest and specification,
then compare the receipt's manifest_digest. For a Git commit source revision,
validate specification rows from `git show <revision>:<path>`, so working-tree
edits cannot change the meaning of an applied batch's pinned specification. No applied identities are rewritten.

## Migration

Specifications: split legacy `Owner and options` cells into `Owner` and
`Options and recommendation`; retain IDs, add explicit founder delegation
`Delegates:` lists and a Change history line. Never renumber questions or
decisions. Ambiguous owners or undelegated coordinator choices need the founder
or product shaping. Publication enforces the Owner column.

Trackers: a person migrates published legacy questions in place under Foreman
CONTRACT.md §6.3, assigning identities and explicitly linking intended answers.
Existing `needs: human` product calls become founder-owned questions through
human migration. Migrate a legacy existing-issue blocker before a manifest
relies on it. The publisher never rewrites historical tracker questions.

After apply, verify and release still require an existing blocker's identified
source question, but do not require its `needs: decision` label: Foreman decide
removes that label when the questions are answered. Preview and apply keep the
initial open-and-gated requirement. Current tracker lint and reviewed reference
facts remain enforced during verification and release.
