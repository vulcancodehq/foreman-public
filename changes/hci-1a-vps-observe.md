# feat(vps-observe): add zero-Tokio read-only host and guest observation helper

## What changed

The native bundle has a new root helper, `share/foreman/libexec/vps-observe`. An unprivileged account runs it through `sudo` without arguments and sends one JSON request on stdin. It answers with fixed-schema summaries of the host's containers, units and metrics and of the Foreman guest, or relays events and transcripts.

Transcripts are refused until the root-owned `/etc/vps-observe/policy.json` grants them, and end when the grant is removed.

## Why

Viewing the workloads of an unattended host should not need Docker, journal or root access.

## Decisions

- `unit-status` reads `systemctl show` output by property name instead of with `--value`, because `systemctl` prints properties in its own order.
- Transcript lines are JSON records, so that withheld text and the source stream stay visible.
- Every slot is a `flock(2)` lock that stores its last start. This gives one mechanism for the concurrency limit and the start rate, and a killed helper leaves no stale slot.
