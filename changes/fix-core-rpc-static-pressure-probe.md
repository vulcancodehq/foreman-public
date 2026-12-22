# fix(foremand): inject static pressure probe in core RPC event tests

## What changed

The shared core RPC test daemon and the two adjacent event subscription tests use a static `Normal` host pressure probe.

## Why

On hosted `macos-15` runners, advancing the paused Tokio clock triggered real host pressure polls during the 30-second batch window. A pressure change could add an unexpected event before the batch completion frame.
