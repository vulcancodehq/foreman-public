# feat(upgrade): refresh roles-helper and sidecar LaunchDaemon plists

## What changed

Upgrades refresh the installed roles helper and unedited sidecar LaunchDaemon plists directly after installing the release. A failed sidecar reload restores the previous plist. Read-only checks compare the installed copies with the current release.

## Why

Root-owned copies need to stay in sync with the release while preserving the operator's edits to service definitions.

## Decisions

Sidecar refreshes compare prefix-adjusted property lists and report manual update commands for local edits. The `foremand` LaunchAgent keeps its local settings through the existing merge.
