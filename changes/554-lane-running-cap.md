# feat(planner): cap running lanes and hold launches during exclusive work

## What changed

Add optional `lanes.max_running` to cap running processes and reserved launches independently of PR review WIP. Plan and launch hold new work during declared bounded reproductions and registered diagnostics, and require an idle machine before admitting a bounded reproduction.

Live `run-diagnostic` commands register machine-wide ownership until completion. `--shared` opts out for lightweight probes; dry runs never register. Dead or recycled runner PIDs cannot hold launches. Offline snapshots ignore live diagnostics, and scoped goals held by capacity report waiting.

## Why

PRs waiting for review should not consume a process limit, and load reproductions need an idle machine to provide useful evidence.

## Decisions

Keep contract version 2 and existing max_parallel and PR-check slot semantics. Use a separate diagnostic ownership registry, and conservatively hold a bounded reproduction's entire lane run. Admission reads do not stop existing lanes or prevent diagnostics registered afterward.
