# feat(supervision): run sidecar LaunchDaemons non-root with per-sidecar socket and private log directories

## What changed

- `launchd` starts `brokerd`, `relayd`, `reviewerd`, `qad` and `diagd` directly as their service accounts through `UserName`, with a `ThrottleInterval` of 2 seconds.
- Default sidecar sockets move to `/var/run/foreman/{broker,relay,reviewer,qa,diag}/` and logs to `/var/log/foreman/{brokerd,relayd,reviewerd,qad,diagd}/`. Explicit socket flags, environment variables and config values still apply.
- A sidecar started without root binds its sockets only as the `--run-as` account, in a directory which that account owns and nobody else can write to.
- `foreman upgrade` provisions the directories before it replaces a sidecar plist, including on hosts without a managed lane directory. If they are not ready, or a sidecar's service account does not exist, it neither replaces nor restarts the sidecar and fails the step. After the move, the root helper removes unused flat sockets and locks.
- `foreman doctor` adds `sidecar_launchd`, which warns about a sidecar plist that is untrusted, lacks the right `UserName` or logs outside its private directory, including through a link.

## Why

The sidecars started as root from binaries that the founder can write, and lane accounts could read their logs.

## Decisions

- The rundir helper accepts a request without `--lane-dir`, so a flat lane socket no longer prevents the sidecar directories from being created.
- Hosts on 0.318.0 or earlier run `foreman upgrade --skip-services`, then `foreman upgrade`. The first command runs the old upgrade code, which would replace the plists before the directories exist, so it must leave services alone.
- The upgrade recognizes the exact 0.318.0 sidecar templates in addition to the previous release's, because the skipped refresh has already replaced the installed copy. It matches no other old version.
- A sidecar started as root still requires a root-owned socket directory and refuses the provisioned ones. Binding as root in a directory that the service account controls would let that account race the ownership change.
