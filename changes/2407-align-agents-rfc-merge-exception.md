# docs(agents): align the RFC merge exception with auto mode

## What changed

The standing RFC PR merge exception in `AGENTS.md` now also covers opt-in `--auto` runs of `foreman-investigate`. They may land a `Verified (findings and proposals)` RFC when all five entry gates and the worktree hygiene landing gate pass and the committed RFC still matches the digest that passed. A missing deterministic RFC hygiene check joins the cases that keep the founder merge.

## Why

The `--auto` handoff follows the standing rules in `AGENTS.md`, which allowed automated landing only for a founder-approved displayed full bundle. Auto runs on this repository therefore met contradictory instructions.
