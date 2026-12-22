# fix(foremand): provision restricted lane workspaces on a documented host

## What changed

- Every `sudo -n -u <lane-user>` command for workspace provisioning, reclaim and trash deletion now runs through `/usr/bin/env`, which the documented `NOPASSWD: SETENV: /usr/bin/env` rule permits.
- The per-account workspace root check uses `lstat`, so it accepts a lane-owned `0700` root that the founder cannot open, without widening it.
- Provisioning asks the lane user whether it can traverse to its account root and read the base tree and mirror. This replaces the mode-bit checks, which ignored ACLs and supplementary groups.
- Under `restricted_users`, `foremand` keeps `mirrors_root` and `bases_root` at mode `0700`. At startup and before each launch it grants each lane user read access through an inherited ACL on the `mirrors/` and `bases/` directories, so code fetched or built later stays readable by the lanes whatever the daemon's umask. The first grant for each lane user also covers every directory and file already present, and a founder-only marker records that it completed.
- `foreman status --json` reports `workspaces_dir` and `lane_users`. `foreman doctor` adds `lane_root_access`, which fails when a lane user cannot traverse to `workspaces_dir` or read `mirrors_dir`, `bases_dir` or the `mirrors/` and `bases/` directories below them.
- Under `restricted_users`, `foremand` refuses a configuration whose `workspaces_root`, `trash_root` or `lane_socket_path` directory sits inside `mirrors_root` or `bases_root`, because those roots are now founder-only.
- `docs/setup.md` says where the shared roots must live and gives the step that creates the per-account workspace roots.

## Why

On a host set up as `docs/setup.md` describes, workspace provisioning failed before any lane started (#1630). The founder decided that repository code under the shared roots stays readable only by the founder and the lane users, with no per-session founder step.

## Decisions

- Lane read access comes from an ACL on founder-owned `0700` roots instead of group bits. Every local account shares `staff`, and an inherited ACL does not depend on the daemon's umask or on git's `core.sharedRepository`.
- The root ACL is not inherited, so the founder-only `.auth` directory under `mirrors_root` stays private. Only `mirrors/` and `bases/` carry the inherited grant.
- Content written before the grant is granted once per lane user account by a breadth-first walk that never follows symlinks and grants each directory before reading it, so anything created in a directory later inherits the grant. A founder-only marker in the root, keyed by the lane user's name and uid, is written only after a complete walk. A walk that fails, or sees an entry vanish or one it must skip, is repeated on the next call.
- The per-account workspace roots are created by a documented one-time founder step, because `foremand` cannot create a directory owned by another user.
