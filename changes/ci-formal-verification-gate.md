# feat(ci): wire TLA+ formal verification and sync_commit drift check into CI

## What changed

Main CI and pre-push checks compare covered files with the audited Git blob IDs in verification manifests. Main CI selects the formal job for changes to models, manifests, the runner, or shared tooling. The job checks drift before running every TLC baseline and its mutation proofs. Its result gates `check`.

## Why

One PR can carry the covered Rust changes, model updates, and refreshed blob IDs. Squash merges preserve the audited file contents, so main can pass the drift check as soon as the PR lands.
