# feat(broker): add Relay-only workflow_app token issuance and capability grant validation

## What changed

`brokerd.json` accepts an optional `workflow_app`. Its App ID must differ from every other App, and its key is loaded into the same locked memory as the other keys.

The broker serves two new operations, `broker.workflow_push_token` and `broker.workflow_merge_token`, to the relay account only. The push token has write access to contents and workflows. The merge token adds pull requests.

`broker.capability.mint` accepts `workflow_grants`. `broker.ping` lists the repositories that are ready for workflow tokens in `workflow_app_repos`, except in replies to lane accounts.

## Why

Publishing workflow files needs a GitHub permission that the lanes and control-plane Apps must never hold. A separate App that only the relay can use keeps that permission away from lanes and `foremand`.

## Decisions

- Without `workflow_app`, the broker refuses workflow tokens and non-empty grants, and everything else behaves as before.
- A repository is ready only when it is allowlisted, its owner has a `workflow_app` installation and the key is loaded. Token requests, `broker.ping` and grant minting share this check.
- Unsorted, duplicate, invalid or excess grants are rejected, not repaired.
- Failed workflow token requests report the HTTP status but not GitHub's message.
- `foremand` does not send grants yet.
