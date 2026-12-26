# fix(upgrade): install foreman-pane-bridge in native upgrade

## What changed

`foreman upgrade` validates, stages and installs `bin/foreman-pane-bridge` in the same transaction as the other native binaries.

`foreman upgrade --release` still installs a release that predates `foreman-pane-bridge` or `foreman-coordinatord`. If either is present in a bundle but is not a regular file, the upgrade refuses the bundle.

## Why

The native tarball already contained `foreman-pane-bridge`, but the upgrade kept its own list of nine binaries and skipped it. The macOS end-to-end check on `main` failed because it expects every packaged binary to be installed.

## Decisions

Installing an older release leaves an already installed `foreman-pane-bridge` in place, as it does for `foreman-coordinatord`.
