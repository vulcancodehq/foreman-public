# refactor(contract): remove epic-verification-missing lint rule and closure-review production human-verification gate

## What changed

- Removed the `epic-verification-missing` filed-spec lint rule from `contract/CONTRACT.md`, `contract/schema/command-results.schema.json`, `crates/foreman-contract`, `contract/fixtures/epic-verification-missing.yml`, `skills/foreman-file/SKILL.md`, and `docs/skills.md`.
- Removed the closure-review `production:` human-verification sub-issue gate in `crates/foreman-contract/src/closure.rs`, `crates/foremand/src/tracker_ops/close.rs`, coordinator closure playbooks, `enforcers.md`, and `docs/commands.md`.

## Why

Unit, integration, and end-to-end tests, isolated Pair review, and independent closure review already verify delivered functionality. Requiring phrase-triggered `needs: human` verification sub-issues forced coordinators and `/foreman-file` to create redundant manual verification tasks under active Epics, blocking automatic Epic closure.

## Decisions

- Retained `production:` parsing as non-gating (like `foreman:`) and kept the `production_items` telemetry column (`0` when a review omits `production:` notes, still counting accepted historical-format notes) so historical Epic closure records remain valid without a SQLite migration or telemetry schema break.
- Kept `foreman measure open-verification` unchanged as the explicit opt-in path for issues declaring performance confirmations, and kept `lane-production-step` unchanged so lanes never run ad-hoc production reads/writes.
