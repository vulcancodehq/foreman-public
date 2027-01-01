# Backlog manifest version 2

Read this when constructing a manifest or diagnosing a preview error. Version 2 is the only manifest version the publisher accepts. Unknown keys are rejected at every level; `foreman_contract` is 2. Batch and item keys are lowercase kebab slugs of at most 64 characters. The source revision is a 40 digit hexadecimal Git commit or `sha256:` plus a 64 digit hexadecimal digest of the specification bytes. Source paths must resolve inside the planning home. If a Git commit is missing after a squash merge or branch deletion, re-plan an unapplied batch with `sha256:` of the exact specification bytes; for an applied or possibly applied batch, keep the manifest unchanged and restore the commit into the planning home's repository.

Top level fields: `version` (2), `repository` (`owner/name`), `foreman_contract`, `batch` (`key`, `title`), `source` (`specification`, `revision`), `milestones` (`title`, optional `description`), `open_questions` (`id`, `summary`, `requirements`, `owner`, coordinator-only `delegation`), `delegations` and `items`.

Each item has `key`, `title`, native `type`, `labels`, `body`, and `requirements`; optional fields are `milestone`, `enabling`, `parent`, `blocked_by`, and `questions`. Non-Epics need a declared milestone. Empty requirements need a nonempty enabling rationale. `parent` names only a batch item. Each blocker is exactly `{ "key": "batch-item" }` or `{ "issue": 42 }`. Requirements IDs are `REQ-` plus digits; question IDs are `Q-` plus digits. The `## Requirements` section in each body repeats exactly the IDs, specification path and revision. Agent work carries `spec: draft`; `spec: ready` and lane fields are forbidden. A question affecting an item must be listed and gated by its identified Decision needed heading plus `needs: decision`, or by a question-bearing blocker, as described under Issue bodies and gates. A `## Foreman` YAML block may have only top-level `not_before` and `deadline` keys.

## Offline snapshot and projection

For offline mode, the caller-supplied snapshot is this package's JSON input. The helper converts it to Foreman's published snapshot format 1 before linting. The input has `repository`; `config` containing `contract`, `areas`, optional `milestones.pattern`, optional `merge`, `control_issue` and `observations_issue` (a positive integer other than `control_issue`); `issue_types` containing Task, Bug, Feature and Epic; `labels` as full names; `milestones` with `title` and `state` (`OPEN` or `CLOSED`); `issues` with `number`, `state`, `title`, `type`, `labels`, `milestone` title or null, `body`, `parent` number or null, and `blocked_by` issue numbers. Optional `sub_issues` is accepted. Supply all open issues that matter to lint and reference checks. A synthetic snapshot cannot prove live tracker freshness. Live mode obtains Foreman's versioned snapshot and reads closed issues through authenticated GitHub access; see [live-preview](live-preview.md).

The helper projects placeholder issue numbers after the highest known issue, appends `publish-backlog:v1` marker lines, preserves intentional gates, and runs the installed Foreman CLI against the projected post-release graph. Apply will add temporary staging holds later; those are excluded from this projection. The projected snapshot declares format 1 (`urn:foreman:snapshot:1`). Before linting, the helper runs `foreman --version --json` once and requires contract 2, snapshot format 1 and Foreman 0.61.0 or later, the first release that reads identified decision headings. Offline merge settings and required checks are inferred from `config.merge`; a synthetic snapshot cannot independently verify live branch protection. Live mode retains the fetched repository settings and raw config. Labels and types must already exist in the target; preview does not configure them. An already present batch marker is a conflict, not automatic reconciliation.

Content digest: SHA-256 of RFC 8785 canonical JSON for `{title,type,labels,milestone,body}`. Labels are sorted and deduplicated; the tool-added staging hold is excluded. Body CRLF becomes LF, the marker is removed, and trailing whitespace at the end is removed. Relations are checked separately. The final body including marker may contain at most 65,536 characters. This package supports JSON values of objects, arrays, strings, safe integers, booleans and null.

## Questions and delegation intent

Each `open_questions` entry has `id`, `summary`, `requirements`, and required
`owner`: `founder`, `coordinator`, or `investigation`. Only coordinator questions
must carry `delegation`, naming a `D-NNN` in the required `delegations` array.
This array may be empty. Each entry has exactly `decision`, `summary`, non-empty
`actions`, and optional `grant` (a lowercase kebab slug of at most 64 characters).
Actions are acceptance-change, design-approval, design-adoption, visual-qa-override, pr-closure, implementation-choice, product-choice, issue-intake, organization-issue-intake, issue-closure,
issue-closure-not-planned, issue-reclassification, recovery-followup and
scope-amendment, retry-extension, production-measurement and staged-verification. Product, external, spend and credential actions are reserved for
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
