# refactor(test): consolidate TrackerWriteClient mocks into foremand test_support

## What changed

Six suites share a feature-gated tracker mock with fixtures, call recording and configurable responses.

## Why

The suites exercise the same tracker operations and failure cases through one implementation.
