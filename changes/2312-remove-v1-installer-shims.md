# refactor(distribution): remove format-1 and npm tarball receipts from the installer

## What changed

`install.mjs verify` and `plan --previous` now reject `format: 1` receipts and receipts that name a `components.foreman.package` npm tarball. The source-ownership guide no longer describes either cutover.

## Why

Those branches existed only to move hosts off agent-plugins releases and the retired npm package.

## Decisions

Previous format-2 releases keep the relaxed asset checks and the `agy plugin uninstall pair` rollback that `foreman upgrade` uses.
