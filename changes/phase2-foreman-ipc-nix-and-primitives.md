# refactor(ipc): use safe Unix primitives for socket IPC

## What changed

Foreman's IPC crate uses safe Unix wrappers for descriptor operations, socket I/O, and peer credentials. Directory provisioning now shares the trusted descriptor walk. The crate provides bounded synchronous command execution, trusted-file error mapping, and async daemon and broker primitives.

## Why

Centralize the Unix behavior sidecars and CLIs rely on and keep Tokio optional for synchronous callers.

## Decisions

Directory enumeration opens the pinned directory with an independent read position. The daemon runner keeps the socket lock through connection drain. A peer-close check leaves queued RPC input available to the next request.

Private state paths resolve existing aliases before validating canonical ancestors. Shared roots accept existing parent permissions and root-owned ancestor symlinks. Bounded command capture returns the direct child's exit status after a short pipe-drain grace.
