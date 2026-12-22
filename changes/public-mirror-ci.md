# ci(mirror): route CI and native release builds through foreman-public

## What changed

Private CI mirrors main snapshots and release tag trees to `vulcancodehq/foreman-public`. The public workflows validate main and build the three native release bundles. Private CI verifies those runs and publishes the release.

## Why

The public mirror runs the heavy checks and builds on GitHub-hosted Linux and macOS runners without repository secrets.

## Decisions

The private repository can run validation and native builds with `MIRROR_CI_ENABLED=false` or the `local_fallback` dispatch input.
