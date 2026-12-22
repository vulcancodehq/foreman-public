# fix(upgrade): detect and recover stale lane Pair hosts

## What changed

Retry lane host listings independently and continue switching the healthy host when another refuses. Missing lane CLIs or registrations fail the host step. Verify installed lane Pair files against the target receipt, including hosts already registered at the target release. Upgrade reports every stale lane host with its reason and a plan command that preserves its known marketplace root.

## Why

An upgrade could report success while leaving both lane hosts on the previous release, and the Codex fallback could fail against an existing marketplace.

## Decisions

Reuse doctor’s digest probe and content comparison without changing doctor behavior or the report format. Listing retries belong to each host, with three attempts and injected two-second waits; remove the whole-run upgrade retry. Keep rollback independent for each host. Allow verified same-release reinstall plans so a stale cache can be repaired even when its registration already names the target; retain receipt verification and checkout refusals.
