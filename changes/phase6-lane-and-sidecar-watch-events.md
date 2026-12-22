# feat(events): emit lane stall, overdue, queued-launch, and sidecar watch events

## What changed

Foreman reports lane exit outcomes and linked PRs, alerts once per attempt on stalls and overdue work, and reports what happens to explicitly queued launches. Authenticated diagnostic and Visual QA observations enter the watch stream alongside default-branch QA check results.

## Why

The coordinator can respond to lane and verification transitions using the watch stream.

## Decisions

The founder socket authorizes queued launches with reviewed lane and PR context. The daemon keeps requests in memory and checks current admission when the blocker closes. Sidecars retain ownership of their state and expose bounded observations through their founder-authenticated sockets.

## Known limits

Pending queue requests are cleared on daemon restart. Sidecars retain the latest 128 observations each until restart. Default-branch results use an explicit GitHub check on a known merge commit. Running QA after a merge remains outside this change.
