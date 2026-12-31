# test(macos-e2e): add schema guard, check-failed wake, PEM compaction, and isolation checks

## What changed

The offline macOS suite now:

- validates the JSON output of 12 `foreman` commands against `contract/schema/command-results.schema.json`, and records the commands without a schema in its private diagnostics;
- fails the CI check of a parked, armed pull request, resumes the lane with `--reason check_failed`, and merges the reviewed fix;
- prints a private key split over several records of stdout and stderr, and checks that logs, stored files and debug bundles hold no part of it;
- checks that the `foremand` launch agent sets `SessionCreate`, and that Seatbelt closes a TCC-protected folder and `/Volumes` to a lane.

## Why

These paths cross process and account boundaries that the Rust tests cover only in parts.

## Decisions

- The `macos-e2e` job installs the Node dependencies before it prepares the fixtures.
- Only output of the installed CLI that exited with 0 is validated. Unit tests replace the CLI with partial synthetic output.
- A schema violation, malformed JSON included, ends a poll at once and survives lane cleanup.
- The text that `launchctl print` shows for a created session is only a diagnostic, because it is not verified on `macos-15`.
