# fix(lanes): run cache and IPC fixtures in sandboxed lanes

## What changed

The cache and IPC tests create fixtures under the process temporary directory and register its ancestors with the existing test-only helper. The socket test sizes its filename from the fixture directory's byte length.

## Why

Seatbelt denies lane writes to `/tmp`. The lane's private umask also masks fixture directory modes during creation, so the cache tests set the required modes after creating the fixtures.
