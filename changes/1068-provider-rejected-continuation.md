# feat(lanes): continue a lane after a session-bound provider rejection

## What changed

A lane whose latest attempt ended on the closed provider message `No allowed providers are available` records host-failure kind `provider_rejected`. Watch, launch and resume classify it from the final Claude `result` event with `is_error: true`, from Codex terminal error events and from stderr.

The recorded failure is exempt from the charged automatic attempt budget and counts toward the five-failure host bound. `plan` and `state` admit a fresh session on the one open same-repository closing PR with reason `continues PR #N (provider rejection on attempt <a>)`, and the launch prompt names the provider rejection.

`launch` gains `--message <text>` for a continuation: the text appears in the prompt after the continuation block and is never persisted. A launch that does not continue a host-failure PR refuses with exit 2 without writing, as does a blank message. `resume` refuses a current-attempt `provider_rejected` with full evidence retained and directs the coordinator to a fresh plan and launch instead of reopening the poisoned session.

## Why

A session-bound provider 400 fails every resumed request with the same error, so resume retries spent the attempt budget without a chance of success. Continuing in a fresh session on the existing PR branch reuses the existing usage-limit recovery path and lets the coordinator carry a correction.
