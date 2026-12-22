# ci(check): run suites concurrently, skip unchanged packages and trim redundant tests

## What changed

Main CI runs the Foreman suite two files at a time, and the Pair and workflow suites in their own jobs only when their package (or `contract/` for workflow) or the shared toolchain changed since the last passing `main` run. A single `check` job aggregates the results for main health and release. The scenario catalogue runs once per variant, and skill and CLI help checks read help in-process.

## Why

The private runner has two vCPUs, so Node ran the CPU-bound Foreman suite one file at a time, and the Pair suite ran after it on every push, although few pushes change Pair. `check` took about 12 minutes.

## Decisions

Selection diffs against the last passing `main` run, so a later unrelated commit cannot hide a package failure; a manual dispatch runs everything. Concurrency is set in CI only, keeping local defaults. Both scenario regressions run in one candidate pass and assert the union of their targets.
