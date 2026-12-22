# refactor(foremand): harden workspace access and restricted reclaim

## What changed

Concurrent launches share ACL work for each lane user and code root. Foreman checks directory identities and ancestry before granting access, rejects mount crossings during the walk, and refreshes parent access after a permission reset without walking unchanged trees. Missing primary users and account lookup errors stop the grant. An absent optional routed user is still supported.

Restricted cleanup rejects linked path components and mount crossings. Checkout permission repair refuses hard-linked files. Foreman batches large workspace listings by byte count and rejects oversized command output.

## Why

Concurrent grants repeated expensive walks. A lane could redirect path-based cleanup through a symlink or prevent it by narrowing permissions on its trash directory.

## Decisions

The lane runs filesystem operations through the installed daemon binary after switching users. Each startup sweep excludes its own run’s staging names. A timed-out helper can finish moving files without racing deletion. The next startup reclaims its leftovers. A bounded worker removes staged trees in the background and drains pending deletions at shutdown. The direct Git reaper remains responsible for founder-owned workspaces.
