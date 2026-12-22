# refactor(host-config): share host policy and RPC types

## What changed

Host config owns the model catalogue, resolves role plans with all valid role efforts, and records host installation, sandbox state, and routing metadata. Pair config and the roles helper share descriptor-pinned IPC file operations. Diagnostics, QA, and queued launches use shared protocol types.

The default reviewer model changes from `gpt-5.4` to `gpt-6.2-sol` for Codex and from `claude-opus-4-6` to `opus` for Claude.

## Why

The dependency now runs from host config to synchronous IPC. Shared wire types keep sidecar observation and queue response fields consistent across clients and daemons.

## Decisions

Protocol owns the common credential allowlist so the broker and subprocess code share one policy.

## Known limits

Wave 11 (Seam A) will migrate the `foreman-cli` consumers in `skills.rs`, `routes/plugins.rs`, and `upgrade/lane_pair.rs` to `HostDescriptor`.
