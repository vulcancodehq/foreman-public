# fix(security): harden capability handling and privileged operations

## What changed

Capability types redact bearer tokens in debug output and clear token storage on drop where the crate already supports zeroization. Upgrades to the roles helper, LaunchDaemons, and user LaunchAgents require trusted destination directories. The executable passed to `sudo` also requires a trusted directory chain. Daemons verify the configured peer UID or the service account UID on system broker and diagnostic sockets. RPC servers authorize peers before reserving connection capacity. Process setup supplies a valid pointer when clearing supplementary groups.

## Why

These changes limit accidental token disclosure, prevent untrusted groups from modifying privileged install paths, and keep unauthorized peers from using connection permits.

## Decisions

Native `--prefix` installs support Homebrew's group-writable directories. When the running Foreman executable fails the trust check, elevation uses the verified staged release executable. Custom sidecar sockets use an explicit expected UID when configured.
