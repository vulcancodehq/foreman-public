# feat(supervision): provision sidecar socket and private log directories via root rundir helper

## What changed

A new root-owned helper, `/usr/local/libexec/foreman/rundir-helper`, provisions `/var/run/foreman`, the founder's lane socket directory, a socket directory for each installed sidecar account and a private log directory for each under `/var/log/foreman`. On macOS, the founder can read the private logs through an ACL and lane accounts cannot.

`foreman upgrade` installs and refreshes the helper, runs it when a directory needs repair and points `com.vulcancodehq.foreman.rundir.plist` at it. `foreman doctor` has a new `rundir` check for the helper and the directories.

## Why

The boot job ran the founder-writable `foreman` binary as root, so any process running as the founder could gain root at the next boot. The new directories let a later release run the sidecars without root and keep their logs from lane accounts.

## Decisions

- The helper checks every existing directory before it changes any. It refuses symlinks, unexpected owners and directories that others can write to through the mode or a macOS ACL, instead of repairing them.
- Trusted directory chains in `foreman-ipc` now refuse an ACL that lets anyone except root or the expected owner change a directory. Read-only and deny entries are still accepted. This applies to every caller.
- Root helpers and the boot plist must belong to `root:wheel` and carry no ACL. `foreman upgrade` replaces one that does not, including the roles helper, and removes any copied or inherited ACL before it publishes a root-owned file.
- The boot plist and directories change only after the helper matches the release. The plist is migrated before the directories, so an unsafe directory cannot keep the old root job in place.
- If no lane directory needs the old boot job, `foreman upgrade` removes it. It leaves the job in place and reports a failure when it cannot determine the lane socket, or when the plist was edited or is not in a trusted directory.
- The helper, `upgrade` and `doctor` share one directory layout and argument format in `foreman-ipc`.
- Lane directories cannot use the sidecar directory names `broker`, `relay`, `reviewer`, `qa` and `diag`, in any letter case.
- `foreman __foreman-install-release ensure-rundir` keeps working for boot plists that have not been migrated. It now refuses unsafe directories too.
- A missing helper or directory is a `doctor` warning, so the upgrade that first ships this check still succeeds. `--strict` fails on it.
- The upgrade that first ships the helper still runs the previous version's installer. Run `foreman upgrade` once more to install the helper and migrate the boot plist.
