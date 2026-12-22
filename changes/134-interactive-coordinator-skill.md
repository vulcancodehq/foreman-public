# feat(coordinator)!: make foreman-coordinator an interactive skill

## What changed

Renamed the coordinator skill and made it supervise lanes in a founder-started interactive session, using current Foreman state and one background watch. Updated init, doctor, setup guidance, and skill tests.

## Why

The founder can see progress and answer coordinator questions in the session, while issue decisions remain durable in GitHub.

## Decisions

Kept the run command and its dedicated documentation for #135. Direct interactive gh issue writes use the founder login until #139.
