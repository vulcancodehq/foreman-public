# fix(lanes): run doctor and soak tests inside sandboxed lanes

## What changed

The doctor cache test uses the process temporary directory. The doctor test and soak child register that directory and its ancestors before checking the cache root or starting the daemon.

## Why

Seatbelt denies writes to `/private/tmp`, and the lane's writable temporary directories lie beneath a founder-owned ancestor.

## Decisions

Only test dependencies enable registration. Ownership and permission checks can recognize registered directory identities at ancestor steps. The cache root and daemon leaf directories still undergo their regular checks. The doctor fixture sets the account directory mode explicitly so it works with the lane's umask.
