# refactor(tests): use one serial test list

## What changed

Local checks and CI select shared and serial Foreman tests through the runner using `test/support/serial-files.json`. Lane identity tests now run in the shared pool.

## Why

Changing serial membership should require one list edit, with complete and disjoint shared discovery preserved across CI shards.
