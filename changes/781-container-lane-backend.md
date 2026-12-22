# docs(design): record the container lane backend investigation

## What changed

Adds `docs/design/0004-container-lane-backend.md`, indexed from `docs/README.md`. The record describes a candidate container shape for llm-box lanes, inventories every foreman module that assumes a shared kernel with the change it would need, compares the container boundary with the current account boundary, and gives a recommendation, a rough size and a founder-run spike plan for #784.

## Why

The founder asked whether containers would replace the sudo-based lane boundary with a cleaner one on llm-box (#781). The spike and the proceed/stop decision moved to #784, so this change records the design basis the founder and the spike start from. Nothing here implements or changes the current boundary.

## Decisions

Recommendation: **proceed for llm-box only**, conditional on the #784 spike; keep the macOS account boundary on the founder's Mac and keep the reviewer and broker outside the lane container. The broker keeps its request kinds, allowlist, fixed permissions and usage log; only caller authentication changes because `SUDO_USER` has no cross-container meaning. Two starting assumptions in the issue were corrected from the code at `a809b73`: the macOS guards are not in `src/doctor/doctor.ts`, and the diagnostic identity is also pinned to `/Users/<user>`.
