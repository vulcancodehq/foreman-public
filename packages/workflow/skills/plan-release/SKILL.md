---
name: plan-release
description: Turn an existing product specification into a coherent first release and a proposed backlog manifest. Use for direct release planning, returning to a saved plan, or re-planning after a requirement changes.
metadata:
  author: vulcancodehq
  status: draft
---

# Plan a release

Start from the specification in the product's planning home. The file on disk is authoritative. Produce a reviewable release plan and version-2 proposed backlog manifest; do not publish issues. This draft method does not establish product correctness merely by producing valid JSON.

## Capabilities and boundaries

You need file read/write access in the planning home and a way to compute SHA-256 over exact specification bytes. This is the required revision capability; reading a Git commit is an optional alternative under the rule below. Without SHA-256 capability, leave the manifest **Unfinalized, not ready for publication preview** and report the missing capability. The target repository's Foreman areas and `milestones.pattern`, and existing issue numbers supplied by the founder, are useful but optional. Mark unavailable label, milestone, and existing-issue facts **unverified; checked at publication preview**. Never guess a tracker fact.

This skill does not read or write GitHub, run Foreman, start a coordinator, or publish a batch. A planning answer does not authorize publication, spending, launching, store submission, or outreach. Research supplied materials when possible; if a needed research capability is absent, record the resulting question and explain the limitation.

## Entry and outputs

Read [intake and change](references/intake-and-change.md) on every entry, including when a specification or manifest already exists. Check readiness and summarize settled decisions before asking only about material gaps. If the specification is missing or lacks required sections, report the missing sections and stop. Keep routine planning choices in the plan. Edit the specification only under the change rules in that reference.

Use the planning home containing the specification. Unless the founder names other paths, write `plans/<batch-key>/release-plan.md` and `plans/<batch-key>/manifest.json` there. Set `source.specification` to the specification path relative to the planning home. Read [the release plan template](assets/release-plan-template.md) when creating a plan.

Before mapping the whole-vision journey, changing a release boundary, or proposing items, read [release planning](references/release-planning.md). Begin with the specification's `release-1` assignment. Keep later and withdrawn scope visible in the plan but out of the manifest. Ask the founder to confirm a consequential boundary change. Prefer a release Epic and one-PR vertical agent slices; use a verifiable foundation or investigation exception only when it actually blocks a slice. Keep human work and unresolved decisions as explicit gates; put agent-runnable acceptance checks and their verification recipe entries in the agent leaves they verify.

Before writing or editing JSON, read [manifest v2](references/manifest-v2.md). Before writing issue bodies, read [issue bodies](assets/issue-bodies.md). Compute the source revision **after** any permitted specification edits. Before finalizing, `open_questions` must exactly mirror the consequential unresolved `Q-` rows of the final specification bytes, or the manifest stays unfinalized. Default `source.revision` to `sha256:` plus the lowercase hex SHA-256 of the exact final specification bytes. A plan made before merge always uses the hash. Never commit from this skill.

Use a 40-hex Git commit only when the founder asks for one and you can establish durable reachability yourself: the commit must be reachable from the default branch remote-tracking ref of the planning home's repository, and `git show <commit>:<path>` must equal the on-disk specification bytes. Check ancestry with `git merge-base --is-ancestor <commit> <ref>`, using `refs/remotes/origin/HEAD` or the named default-branch remote-tracking ref. Use the planning home's repository, not the target tracker, and local refs only; do not fetch. Do not ask the founder to confirm this discoverable fact. If either check fails, or the ref or evidence is missing, use the hash and record why in the plan's Handoff.

Before handoff, read [coverage review](references/coverage-review.md) and record its matrix, dependency check, and findings in the plan. Resolve gaps or make the unanswered consequential choice a visible `Q-` row and gate affected work. Report that structural and Foreman validation occur at publication preview; the planner does not claim those checks were run. Hand over the plan, proposed manifest, source revision, unresolved gates, unverified tracker facts, and review limits.
