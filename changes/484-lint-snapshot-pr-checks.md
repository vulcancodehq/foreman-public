# fix(snapshot): keep saved PR checks within snapshot format 1

## What changed

Pull request checks saved by `--save-snapshot` contain only name and state, so `lint --snapshot` accepts the saved file even when a pull request has checks.

## Why

The writer included diagnostic metadata that the snapshot schema rejects. The regression test saves and replays a synthetic repository snapshot through the CLI.

## Decisions

Keep snapshot format 1 and its schema unchanged. Existing invalid snapshots must be regenerated with the fixed release.
