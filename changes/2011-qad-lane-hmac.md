# feat(security): enforce per-lane HMAC capability auth on qad qa-lane.sock

## What changed

- `foreman-qad` requires a valid `FOREMAN_LANE_CAP` when a lane calls `qa.status`, `qa.gate` or `qa.publish`. A lane reaches only the pull requests of its own issue. `qa.status` answers for the last head that the daemon confirmed; `qa.gate` and `qa.publish` check the live head on GitHub before they write. `qa.ping` and founder calls need no capability.
- `pair status-qa`, `pair qa-gate` and `pair qa-publish` send `FOREMAN_LANE_CAP` when it is set, except with `--founder`. Founder calls, including `pair qa-assess`, also drop a `capability` found in the `--input` file.
- `pair wait` removes the capability from the message of a `stale_pr` refusal, as it does for every other error.

## Why

Lanes share an operating system account, so the peer UID alone let one lane read the Visual QA status of another lane's pull request, publish reviews on it or update its gate check.

## Decisions

- `foreman-qad` uses the verifier in `foreman-ipc` that `foreman-relayd` and `foreman-reviewerd` use, and accepts the same token.
- The daemon verifies the capability before it parses the rest of the request, and confirms the pull request before it reads its store, checks or reviews.
- If a head moves without the daemon noticing, `qa.status` can still answer for the old one, because it only reads. `qa.gate` then gets `forbidden`, and `qa.publish` gets `qa_error` from the publisher's own check. Neither writes anything, and later lane calls for the old head get `forbidden`.
- When the QA App is not configured for the repository, a lane with a valid capability still gets that answer from `qa.status`. The daemon then has no token to look up the pull request, and the answer contains nothing from GitHub or its store.
