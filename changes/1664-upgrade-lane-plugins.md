# fix(upgrade): install the release's Pair plugins for lane accounts

## What changed

`foreman upgrade` now updates the Pair plugins of each lane account that `foremand` reports, on each host it can start the way `foremand` launches lanes, with the `harness_commands` and lane `PATH` that `foremand` status now reports. It verifies your copy of the release and copies it afresh to `/Users/Shared/vulcancode/releases/<version>/`, which lane accounts can read, after checking that no other account can change that directory chain. Before it changes anything, it checks that no other account can change the release in `--releases-dir` that it will run. As each account, it compares the plugin files each host loads with the release digests, and where they differ it runs the release's `install.mjs plan` and its commands. A failed account or host gets its own step with a fix for its cause that quotes the failing command for the shell, and makes the upgrade exit `2`; the rest are still updated. A missing primary account fails, and a missing routed account is skipped. Running it again on the installed version repairs a lane account that is behind, without `--force`. `--check` and `--dry-run` list the lane steps without changing anything. The upgrade records the result, and the new `foreman doctor` check `plugins/lane_pair` reads that record.

## Why

The Rust upgrade refreshed only the calling user's plugins, so lanes kept reading Pair from an old release and followed outdated review rules while `foreman doctor` reported nothing.

## Decisions

- Compare the plugin's file digests with your copy of the release rather than the Pair version, which stays the same across releases. Only regular files are hashed, and each lane command stops after 120 seconds. Codex is listed with `--marketplace vulcancode-local` so the listing never waits for its remote catalog.
- Trust `--releases-dir` by ownership and mode rather than by where it is: every directory down to `<releases-dir>/<version>/`, and everything in a distribution already there, must be owned by you or root, writable only by its owner and not a symlink. The same goes for the earlier release passed as `--previous`: yours before anything changes, and for a lane only a release in the shared tree, so nothing a lane account registers elsewhere is verified or traversed. That refuses a link out of the shared tree, a planted or writable version directory or installer and a tree another account owns, with no special case for the shared tree, and an upgrade with no lane accounts never looks at the shared tree. The check changes nothing, runs before any binary is replaced, and creates a missing version directory `0700`; only the lane copy is created or widened.
- `--previous` comes from the release the account's marketplace is registered from, not from the shared directory.
- `foreman doctor` reads the record instead of running commands as each lane account, keeping it free of `sudo` and child processes; `foreman upgrade --check` checks the lane accounts live.
- A failed lane switch is reported with its rollback commands, as for your own plugins, and is not rolled back automatically.
