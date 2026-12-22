# feat(doctor): warn when registered Pair distributions differ from Foreman

## What changed

Doctor compares the registered Claude and Codex distribution receipts with the running Foreman version and prints the matching release asset and replacement plan commands. Known drift warns without blocking readiness; unavailable metadata remains unknown. Setup documentation explains the separate Pair upgrade.

## Why

Global npm upgrades refresh Foreman and coordinator skills but leave Pair registered to its previous distribution, even when Pair's own version has not changed.

## Decisions

Check only coordinator and implementer hosts already probed by doctor. Preserve unknown status when another host has known drift, so missing evidence cannot receive the warning exemption.
