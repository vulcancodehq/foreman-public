# fix(test): fix routed-Seatbelt test parity, Linux ETXTBSY, and webhooks_sync decoupling

## What changed

- `lane_lifecycle` and `workspace_access` recognize an account's paths by their first component under the workspaces root, not by a `/routed/` substring.
- The fake GitHub accepts port 0, and the unit-test harness uses it. The macOS E2E suite keeps the default listener on ports 41000 to 48999.
- The scripted-lane test forwards `TMPDIR` to the process that it spawns.
- The `coordinator_label` test runs one checked-in `hc` script through a symlink and never writes an executable.
- `ApproveMergePlan` lives in the integration `harness` module, and the `lane_lifecycle` submodules name their imports.

## Why

Routed lanes run tests under a temporary directory whose path contains `/routed/` and the packet filter keeps lanes from connecting to low loopback ports, so correct code failed there. Rewriting a script that was just executed can fail with `ETXTBSY` on Linux. The import from `webhooks_sync` and the wildcard imports made a change to `webhooks_sync.rs` alone select every `foremand` integration test.
