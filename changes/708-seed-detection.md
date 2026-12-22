# feat(diagnostic): detect missing seeds and prepare configured repositories

## What changed

Doctor reports pnpm seed readiness at the default branch head. Status alerts on missing completed seeds. Founder-owned diagnostic configuration can list repository checkouts, and `prepare-diagnostic-seed --all` previews or explicitly applies preparation for that list.

## Why

Dependency and toolchain changes can leave diagnostics and local checks without usable seeds. Detection exposes the gap before an investigation is blocked, and batch preparation lets the founder keep managed repositories current in one invocation.

## Decisions

Detection shares key computation and structural seed validation across command surfaces and reads only committed objects and seed inventories. Unknown conditions remain doctor diagnostics. Preparation stays founder-run, with no watch event, notification or ledger state.
