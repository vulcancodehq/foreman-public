# Issue body patterns

Read when writing item bodies. Replace placeholders with outcomes and choices from the specification and release plan. A release Epic needs Goal, Why and Requirements; its empty requirements have a grouping rationale in `enabling`.

Goal states the concise intended outcome. Why explains the current friction, who it affects and the reason to address it. Write Why as one nonempty short paragraph of natural prose with good flow, no semicolons, no dashes and no bullet lists. Use concrete supplied context without invented benefits, generic claims or unnecessary implementation detail. This applies to grouping Epics, agent leaves, foundation and investigation leaves, and human leaves. Why supplements `enabling` and Requirements without replacing either.

```md
## Goal

<Outcome this leaf delivers.>

## Why

<Current friction, who experiences it and why addressing it matters.>

## Done when

- [ ] <Observable success with a feasible verification method.>
- [ ] <Applicable failure or recovery, observed by a feasible check.>
- [ ] Check `<check-id>` from the consumer's verification recipe observes <outcome>.
- [ ] The recipe has a `<check-id>` entry that drives this outcome.

## Out of scope

<Boundary, including later scope.>

## Choices made

<Outcome-defining decisions and bounds of delegated choices.>

## Requirements

- REQ-001: <relative-spec-path> @ <revision>
```

The check lines are optional: use them only when the leaf needs a real app end-to-end check, at most one check per leaf. The leaf adds or updates its check entry. Never write “a live run passes”; a proposed check ID is **unverified; resolved at Foreman refinement** unless the founder supplied it. Use `- None; see enabling rationale. Source: <relative-spec-path> @ <revision>` for a foundation, investigation, or Epic with empty `requirements`. Add `## Decision needed, YYYY-MM-DD (Q1; <owner>; source: <relative-spec-path>#Q-NNN)` only when the item itself carries `needs: decision`; give the question, options, recommendation basis, and owner. Add `## Foreman` only for founder-stated `not_before` or `deadline` dates:

````md
## Foreman

```yaml
not_before: YYYY-MM-DD
```
````

A grouping Epic uses this shorter body and keeps its separate `enabling` rationale:

```md
## Goal

<Group the release outcome.>

## Why

<Current coordination friction, who experiences it and why this grouping matters.>

## Requirements

- None; see enabling rationale. Source: <relative-spec-path> @ <revision>
```

For a human leaf, use Goal, immediately followed by Why, task-list Done when, and Requirements; add Out of scope and Choices made when they clarify the boundary. Launch, spend, account creation, store submission, other outward or irreversible actions, checks needing unavailable credentials or a non-isolated target carry `needs: human` and no `spec:` label. Neither body nor manifest may assign Foreman lane paths, files, resources, or derived readiness.

A human leaf uses this body, with any clarifying Out of scope and Choices made sections before Requirements:

```md
## Goal

<Outcome the person's action delivers.>

## Why

<Current friction, who experiences it and why the person's action matters.>

## Done when

- [ ] <Observable completion of the human action.>

## Requirements

- REQ-001: <relative-spec-path> @ <revision>
```

Product or preference calls are founder-owned questions on `needs: decision`. Number identified questions Q1, Q2, ... in item questions order. Carry coordinator delegation decisions as `## Decision, YYYY-MM-DD (founder; D1; source: <relative-spec-path>#D-NNN): <summary>` in first-use order, without answers or supersedes. A human leaf with a question also needs its identified heading and decision gate. Delegation text grants no runtime authority.
