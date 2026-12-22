# fix(security): harden RPC debug redaction, peer UID checks, config policy, and revocation fail-closed

## What changed

- Redacted sensitive keys (`token`, `env`, `secret`, `secret_b64`, `capability`, `private_key`, `pem`, `authorization`, `proxy_authorization`, `api_key`, `password`, `passphrase`, `credential`, `credentials`, `bearer`, `jwt`, `cookie`, `set_cookie`, and matching suffixes) and secret-shaped strings recursively in `RpcPayload::Debug`, `RpcRequest::Debug`, `RpcError::Debug`, and `RpcVersion::Debug`.
- Blocked `LaneIdentityPolicy::UnsafeCurrentUserForTests` and `WorkspaceProvisioningMode::EmptyDirForTests` from deserializing or loading via YAML in production builds (`#[cfg_attr(not(any(test, feature = "test-support")), serde(skip_deserializing))]` and `DaemonConfig::validate_production_policy()`, enforced unconditionally in `foremand` binary startup).
- Made `DaemonCore::verify_lane_capability` fail closed with a warning when SQLite cannot read `pending_revocations`, even when unrelated entries exist in the in-memory fallback.
- Switched founder `RpcServer::serve` from `lane_ipc_server_config` to `ipc_server_config` so founder concurrency is no longer silently halved while keeping `LaneRpcServer` halved per UID.
- Replaced plain `File::open` in `pair-cli`'s `read_bounded_utf8` with `foreman_ipc::read_regular_file_bounded_nofollow` to reject symlinks and FIFOs without hanging.
- Centralized sidecar `LOCAL_PEERCRED` `expected_peer_uid` resolution in `SocketEndpoint::service_user` + `foreman_ipc::peer::resolve_sidecar_expected_peer_uid` (resolving symlinks and failing closed on relative `current_dir()` errors), required non-optional `expected_peer_uid` across `pair-cli`, `foreman run-diagnostic`, and `foreman doctor`, and warned on any socket-owner/peer-UID mismatch including uid 0.

## Why

Closes six P0 security defects across the control plane, protocol layer, and synchronous CLIs: debug-log credential leaks, production acceptance of test-only isolation bypasses, fail-open capability revocation checks on store errors, unintended founder RPC throttling, FIFO/symlink DoS in `pair-cli`, and missing `LOCAL_PEERCRED` peer UID verification on sidecar RPC clients.
