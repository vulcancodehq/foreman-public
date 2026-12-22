# fix(doctor): enforce trusted ancestors for restricted workspaces_dir

## What changed

`foreman doctor` checks the canonical workspace path for each restricted lane user and reports the first untrusted directory it finds. The shared-root setup pre-creates founder-owned `git/` and `trash/` before starting `foremand`.

## Why

A workspace path could pass the traversal check with ownership or permissions that the lane's trusted directory checks refuse. On a fresh install, `foremand` needs its founder-owned storage directories to exist under the root-owned shared directory before it starts.

## Decisions

`foreman doctor` prioritizes sudo and directory access repairs. For untrusted paths inside a user's home, it recommends moving `workspaces_root` to a shared directory. For other untrusted ancestors, it gives ownership and mode guidance for the affected directory.
