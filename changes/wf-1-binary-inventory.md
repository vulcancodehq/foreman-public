# refactor(packaging): derive binary release inventory from cargo metadata

## What changed

`scripts/packaging/binary-inventory.ts` derives the release packages and executables from locked `cargo metadata`. Bundle staging, third-party notices and both native build workflows use it. The workflows call its `build` and `smoke` commands instead of listing packages and binaries. Root helpers and unreleased test crates stay explicit.

## Why

Each new binary crate needed the same edits in `build-binaries.yml`, `release-binaries.yml` and several packaging scripts.

## Decisions

The derived inventory is committed as `scripts/packaging/binary-inventory.json`, so tests and the publish job can read it without Cargo. `build`, `smoke` and `third-party-notices.ts check` compare it with live metadata and refuse any difference. Each command uses the snapshot of its `--repo-root`. `third-party-notices.ts update-inventory` refreshes it.
