# feat(pair): add design skill and pinned mockup renderer

## What changed

Pair ships a design skill to both hosts and a standalone `qa-mockup.mjs` renderer. Design lanes produce self-contained HTML, rendered references, self-pinned scenarios, recipe checks and a handoff note in an acceptance-only PR for the founder.

## Why

New UI states need a reviewed design reference before implementation. Pinned rendering, font reporting and refusal of network requests or page errors prevent unusable mockups from becoming references.

## Decisions

Reuse the existing distribution path and copy the small replay profile/Playwright handling without changing replay. Keep design approval with the founder and exercise renderer refusals with a separate synthetic Playwright module.
