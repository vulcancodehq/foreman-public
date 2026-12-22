# fix(foremand): reclaim restricted-user lane workspaces

## What changed

Under `lane_identity.mode: restricted_users`, `foremand` now reclaims a finished workspace as its lane user. The lane user moves the workspace into `.trash` inside its own `0700` account root. The reclaim worker later deletes it there as the same user. Orphaned lane tmpdirs that a crash left beside a workspace are found and moved aside by the lane user the same way, in one command. `foreman verify` asks each lane user which retired or merged workspaces are still present, in one command per account whatever the lane history. At startup, `foremand` deletes what a crash left in each `.trash`. Unrestricted modes are unchanged.

## Why

The founder renamed the workspace into `trash_root`. It cannot do that, or even `lstat` the workspace, inside a lane-owned `0700` account root. So every reclaim failed and workspaces piled up. `foreman verify` could not see them either, so it never tried again.

## Decisions

- The lane user moves its own workspace inside its own account root, through the documented `/usr/bin/env` sudoers rule. No sudo command touches a path outside that root. The founder resolves no path below the per-account root, so a lane-controlled symlink cannot steer a founder operation. The move renames a workspace that was replaced by a symlink as the link, and deletion never follows a link.
- Lanes get no write access to `trash_root`. A lane-side rename into `trash_root` would need it.
- Reclaim accepts only a workspace-level entry, `<account>/<owner>/<repo>/<name>`, in the lane's own partition and outside `.trash`.
- `verify` passes the candidate paths on stdin, so its cost in lane commands does not grow with history and the store needs no "reclaimed" mark.
