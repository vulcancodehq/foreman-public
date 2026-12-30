# refactor(pair): ignore the unused sudo-delegation settings

## What changed

Pair ignores `reviewer_runner`, `reviewer_user`, `broker_runner`, `broker_user`, `qa_runner` and `qa_user` in saved config and launcher files, whatever their value. `pair config show` no longer lists them, and `pair config get`, `set` and `unset` refuse them as unknown keys. The config schema marks them as deprecated and no longer requires `qa_runner` and `qa_user` together.

## Why

The native socket sidecars replaced sudo delegation, so nothing read these settings. Existing files that contain them still load.
