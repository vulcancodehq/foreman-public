# docs(rfcs): add RFC for foreman-investigate RFC mode

## What changed

Added the verified canonical RFC `docs/rfcs/2026-12-31-foreman-investigate-rfc-mode.md` and indexed it under `## RFCs` in `docs/README.md`.

## Why

Checking the verified RFC into `docs/rfcs/` gives the upcoming implementation Epic and its leaves a durable specification on `main` for `foreman lint` and `foreman refine` RFC grounding.

## Decisions

- Extend `skills/foreman-investigate/` with a leading `--rfc` flag and progressively loaded `references/rfc-*.md` files rather than adding a 13th sibling skill.
- Use interactive `hc` terminals for cross-model verification with explicit fallbacks, keeping `foreman-cli` zero-Tokio and avoiding overlap with concurrent Epics.
- Include user-facing workflow documentation updates in `README.md`, `docs/skills.md`, and `docs/architecture.md` as part of delivery, and withhold auto-merge on doc-only RFC PRs.
