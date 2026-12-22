# chore(release): reduce native build artifact retention to 1 day

## What changed

The release build matrix keeps its `native-*` workflow artifacts for one day.

## Why

The publish job downloads them in the same workflow run, so a shorter retention period reduces Actions artifact storage.
