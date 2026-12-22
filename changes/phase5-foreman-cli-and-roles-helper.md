# refactor(foreman-cli): split commands and extract the roles helper

## What changed

The roles writer builds as a standalone synchronous binary. Doctor checks lane path ownership, modes and ACLs in-process and probes sudo readiness once per installed lane account. Routes read shared host descriptors and reject conflicting JSON or TOML plugin settings. Upgrade uses one native installer with atomic replacement and rollback, and refreshes existing helper and launchd installations.

## Why

This keeps the command implementations small, removes per-path sudo probes and gives writable and privileged upgrades the same installation behavior.

## Decisions

Launchd refreshes retain local configuration, executable paths, account names and log paths. Initial system setup stays explicit.
