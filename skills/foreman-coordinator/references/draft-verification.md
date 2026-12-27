## Draft verification

Flag test prescriptions (files, cases, counts, fixtures or undocumented wording) for removal while keeping the behaviour they name. Preserve the reproduction named in `Evidence plan (bug):`. Reject any Choice that adds behavior beyond Goal or Done when, or contradicts Out of scope or a dated decision.

For a visual-only Bug, flag a missing `Evidence plan (bug): Visual QA reproduction` with the scenario path and observable symptom when a `Visual scenario:` bullet is declared, at least one touch matches trusted `visual_qa.ui_paths`, and every touch matches `ui_paths`, `shared_paths`, or `exemptions`.

When the brief includes `design` and `visual_qa.scenarios` for a non-Bug draft, check each non-regression `Rendered element:` against the target scenario's `reference_kind` and `acceptance_details`. Do not approve a non-Bug draft with a non-regression or missing `Rendered element:` on another design's `approved_design` scenario without `Design needed: <element or state>`, a product design issue, or a live dated Decision recording `existing design holds` for that path.

If the draft only changes copy, labels, or data within `acceptance_details` and preserves the approved layout, flag a missing waiver as a small disputed point, giving the exact path for the coordinator's dated `existing design holds` Decision. Require `Design needed: <element or state>` under `## Open questions` for a new UI section, card block, control group, or layout change.

Do not approve a row that quietly narrows a Done-when item. Do not approve a Choice that silently replaces a kept filed Choice. Check that each numbered `Done-when coverage:` row names a design element delivering the whole item at production scale, and check interactions with the brief's epic, siblings, blockers, and production gates. Lesser delivery, even with unchanged Done-when text, needs a `narrowed:` row with its matching quote, reason, and fresh scope-amendment receipt, following [Authorized amendment](playbook-own-pr-authorized-amendment.md#authorized-amendment). Resolve contradictions with kept Choices by correcting the design or declaring a `Dropped choice:` with a reason.

Production checks are never assigned to lanes. Require a `post-merge:` row backed by `run_surface`, a declared performance obligation's coordinator `confirm`, or a receipted coordinator move. Dispute coordinator moves needing a ruling.

Check that the refinement path fits: re-draft a routine draft that changes an interface, ownership, or serialized format. For a routine draft, do not load [Investigation](playbook-investigation.md#investigation) or run diagnostics. Judge whether alternatives differ materially and a cited precedent settles the choice.

Apply checks presence only. Reject a `Scope rationale:` that bundles separable proposals, and a `Commit boundary:` that does not separate async reads from one atomic, fail-closed commit or wrongly claims read-only.

Accept a concise draft without implementation steps when interfaces, boundaries, and coverage are clear.
