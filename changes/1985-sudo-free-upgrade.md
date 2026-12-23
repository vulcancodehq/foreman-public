# feat(upgrade): restart non-root sidecars over IPC and skip unchanged root helpers

## What changed

- Each sidecar accepts a founder-only restart operation (`broker.restart`, `relay.restart`, `reviewer.restart`, `qa.restart` on `qa-founder.sock`, `diag.restart`). It acknowledges the request, drains and exits so that `launchd` starts the new binary.
- On macOS, `foreman upgrade` restarts sidecars with unchanged plists over their sockets. It waits for a new process each time, and for a new broker `generation` before it replaces another sidecar's plist or restarts anything else. It uses `sudo launchctl` only for a sidecar that cannot restart itself.
- `roles-helper` and `rundir-helper` print a digest of their covered sources for `--source-digest`. The upgrade replaces a helper only when that digest differs or the installed file fails a trust check. `scripts/check-rust-invariants.ts` fails when a digest is stale or a new helper source is untracked.
- `foreman upgrade --dry-run` lists the steps that need `sudo` and why, in `sudo_prompts` with `--json`. `target_assets_inspected` is `false` when the target release's templates and helpers are only checked after download.

## Why

Every release asked for several `sudo` passwords even when nothing privileged had changed. A prompt now means that a plist, a root helper or a protected directory really needs root.

## Decisions

- The upgrade reads `restart_supported` from a ping before it asks for a restart. `foreman-relayd` up to 0.319.0 answers an unknown founder operation with `forbidden`, which must otherwise fail the upgrade.
- If the broker is not ready or does not come back, the other sidecars keep their plists, and they and `foremand` keep running as they are.
- A sidecar that `launchd` reloads must answer on its default socket before its step succeeds, also with a locally edited plist, unless that plist names another socket.
- A plist kept because of a broker failure is not remembered. If its template changed in that release, the next run prints the commands that update it.
- A release helper without a digest is compared byte for byte, so rolling back to 0.319.0 or earlier still works.
- Sidecars get 75 seconds to come back, longer than the 55-second drain limit of `foreman-diagd`.
