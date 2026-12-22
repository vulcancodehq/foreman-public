# feat(cli): report snapshot formats in foreman --version

## What changed

The version command reports the supported snapshot format in human output and exposes it as `snapshotFormats` in JSON output.

## Why

Snapshot writers can check format compatibility without inferring it from the package version or parsing lint errors.
