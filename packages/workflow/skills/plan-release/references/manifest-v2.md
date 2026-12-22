# Authoring a version-2 backlog manifest

Read before creating or editing `manifest.json`. This is the author-side contract carried with this skill. The manifest declares intended publication, never progress. A later publication preview checks structure and Foreman compatibility; do not claim that authoring alone validates either.

Use JSON with `snake_case` fields, exactly the fields below, and no unknown keys at any level. `version` is integer `2`, and `foreman_contract` is integer `2`. Batch and item keys match `^[a-z0-9]+(?:-[a-z0-9]+)*$`, at most 64 characters. Titles are not identities. An applied batch key binds to its canonical manifest digest; changing an applied manifest requires a new batch key.

| Top-level field    | Required shape and meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `version`          | Integer `2`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `repository`       | Target `owner/name`; references remain in this repository.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `foreman_contract` | Integer `2`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `batch`            | Object with exactly string `key` and `title`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `source`           | Object with exactly `specification` and `revision` strings. Path resolves inside the planning home; revision defaults to `sha256:` plus 64 lowercase hex digits of the exact final specification bytes, after permitted edits. A founder-requested 40-hex Git commit is optional only if reachable from the default branch remote-tracking ref of the planning home's repository and its specification bytes match; check local evidence yourself, without fetching or asking for confirmation. Before merge, or with failed or missing evidence, use the hash and record why in Handoff. |
| `milestones`       | Array of objects with required string `title` and optional string `description`; titles unique. Each declared milestone is open or created on apply, and matches the target `milestones.pattern` when known.                                                                                                                                                                                                                                                                                                                                                                              |
| `open_questions`   | Array of objects with `id`, `summary`, `requirements`, `owner`, and coordinator-only `delegation`. Mirror every consequential unresolved `Q-` at the source revision. `requirements` is an array of affected `REQ-` IDs.                                                                                                                                                                                                                                                                                                                                                                  |
| `delegations`      | Required array, possibly empty; each entry has decision, summary, non-empty actions, optional grant. Reviewable intent only.                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `items`            | Array of items below; keys unique within the batch.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |

| Item field             | Required shape and meaning                                                                                                                                                                                                  |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `key`, `title`, `type` | Required strings. `type` is a native issue type; contract 2 expects Task, Bug, Feature, and Epic available.                                                                                                                 |
| `labels`               | Required full label-name array. Each item has an `area:` label; agent and human leaves have exactly one `priority:`. Agent leaves have exactly one `spec: draft`. Never `spec: ready`; human leaves use `needs: human`.     |
| `milestone`            | String required for every non-Epic, naming a declared milestone; optional on Epics.                                                                                                                                         |
| `body`                 | Required string with the issue sections described in the issue-body asset.                                                                                                                                                  |
| `requirements`         | Required array of `REQ-` IDs. Empty only with nonempty `enabling` rationale for a grouping Epic, foundation, or investigation.                                                                                              |
| `enabling`             | Optional nonempty string explaining an item without direct requirement coverage.                                                                                                                                            |
| `parent`               | Optional key of an item in this batch only. Never reparent an existing issue.                                                                                                                                               |
| `blocked_by`           | Optional array; each entry has exactly `{"key":"batch-item-key"}` or `{"issue":123}`. The latter is a founder-supplied same-repository number, unverified until preview. Resolve all references and keep the graph acyclic. |
| `questions`            | Optional array of consequential `Q-` IDs from `open_questions` affecting the item.                                                                                                                                          |

The `## Requirements` body section must contain precisely the IDs in `requirements`, one line per ID: `- REQ-001: <relative-spec-path> @ <revision>`. For an empty array, use `- None; see enabling rationale. Source: <relative-spec-path> @ <revision>`. A question affecting an item's requirements must appear in `questions` and have either `needs: decision` with a dated `## Decision needed, YYYY-MM-DD (Q1; founder; source: <relative-spec-path>#Q-001)` section or a `blocked_by` edge to an item carrying that same question. Check the question-bearing blocker yourself. A `## Foreman` YAML block may contain only `not_before` and `deadline`, on founder-stated dates. Do not include `run_surface`, lane data, future paths, resource reservations, or derived readiness labels.

Annotated skeleton (replace placeholders and add real acceptance before handoff):

```json
{
  "version": 2,
  "repository": "owner/product",
  "foreman_contract": 2,
  "batch": { "key": "product-r1", "title": "Product first release" },
  "source": {
    "specification": "specification.md",
    "revision": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  },
  "milestones": [{ "title": "M1 First release" }],
  "open_questions": [
    {
      "id": "Q-001",
      "summary": "Owner chooses the offer",
      "requirements": ["REQ-001"],
      "owner": "founder"
    }
  ],
  "delegations": [],
  "items": [
    {
      "key": "release",
      "title": "Product first release",
      "type": "Epic",
      "labels": ["area: app"],
      "body": "## Goal\nGroup the first release.\n\n## Why\nReaders need one place to find the work required for the first release.\n\n## Requirements\n- None; see enabling rationale. Source: specification.md @ sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "requirements": [],
      "enabling": "Groups the release outcome."
    },
    {
      "key": "offer",
      "title": "Deliver an optional offer",
      "type": "Task",
      "labels": ["area: app", "priority: p2", "spec: draft", "needs: decision"],
      "milestone": "M1 First release",
      "parent": "release",
      "questions": ["Q-001"],
      "body": "## Goal\nDeliver an agreed offer.\n\n## Why\nPeople presented with an optional offer need to know they can decline it and keep using the product.\n\n## Done when\n- [ ] A person can decline and continue.\n- [ ] Check `offer-decline` from the consumer's verification recipe observes that declining preserves access.\n- [ ] The recipe has an `offer-decline` entry that drives this outcome.\n\n## Out of scope\nLater features.\n\n## Choices made\nOffer terms await the owner; check ID unverified, resolved at Foreman refinement.\n\n## Requirements\n- REQ-001: specification.md @ sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\n## Decision needed, 2026-09-30 (Q1; founder; source: specification.md#Q-001)\nOwner chooses the offer after comparing the documented options.",
      "requirements": ["REQ-001"]
    }
  ]
}
```

The skeleton's digest and acceptance are illustrative, not a real specification or release decision. Structural validity does not prove requirement coverage, journey integration, or a correct dependency graph.

## Identified decision contract

Publication accepts only version 2 and requires Foreman 0.61.0 or later, the
first release that reads identified decision headings.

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
