# feat(eval): compare skill revisions with blinded scenario runs

## What changed

Add checkout-only `foreman eval` with a default dry run, spend refusal, blind labels, host-observed evidence and a different-family judge. Persist synthetic reports outside git and allow lessons to cite eval cases under the existing acceptance checks.

## Why

Skill changes need comparable behavioral evidence before merge, with explicit limits on model spend.

## Decisions

Reuse the scenario live harness and retain deterministic grades alongside judge scores. Refuse skill/case combinations the harness cannot exercise, preserving specialist handoff stubs. Keep incomplete reports and conservative spend accounting after host or judge failures. Claude receives a dollar budget; unknown Codex costs count at the ceiling with bounded turn time.
