# refactor(state)!: remove readers for retired local state and manifest formats

## What changed

Foreman reads only the local state and manifest formats it writes today.

- **Ledgers are version 2.** A version-1 ledger that holds records is refused: every ledger-backed command exits 2 with an error that names the file and says to move it aside, or to set `"version": 2` and add `"reservations": []` to keep its records. A version-1 ledger holding only `version`, `repo` and an empty `lanes` array, such as the `qa-slots` and `pr-check-slots` lock ledgers older releases created, still loads as an empty version-2 ledger.
- **Watch baselines** written before 2026-10-20 are quarantined and rebuilt. Current baselines load unchanged and repeat no alert.
- **Upgrade** requires the `FOREMAN_UPGRADE_*` variables that parents from 0.233 pass, and skill installation no longer repoints links from before 0.122.
- **The backlog publisher** accepts only manifest version 2 and checks Foreman with one `foreman --version --json` probe.

## Why

Only three dormant repositories still held such state, yet every change to these loaders had to keep the old paths working.

## Decisions

- A retired format is refused or quarantined, never silently misread.
- Lock-only version-1 ledgers stay readable, because refusing them would stop Visual QA and PR-check slot claims after an upgrade.
- Before installing this release, move aside any version-1 `ledger.json` that holds lanes under `~/.local/state/foreman/<owner>/<repo>/`.
