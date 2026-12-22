# ci(check): split the Foreman suite across parallel runners

## What changed

Main CI runs the Foreman suite as three parallel jobs: the scenario catalogue with typecheck, and every other test file in two Node test shards, one with the CLI help smoke step. The aggregate `check` fails when any part fails.

## Why

After #400 the Foreman suite was the critical path of `check`, at about 4 of its 5 minutes.

## Decisions

The scenario test runs alone because Node's `--test-shard` alone put both heavy files in one shard. The other files are globbed, so new test files always run, and split with `--test-shard`.
