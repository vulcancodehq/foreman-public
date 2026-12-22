# feat(foremand): refresh control-plane GitHub App installation tokens

## What changed

With a control-plane App configured in the broker, `foremand` uses installation tokens scoped to each owner’s allowlisted repositories for sync, tracker writes, check runs and HTTPS mirrors. It refreshes credentials before expiry and retries a rejected API or HTTPS Git credential once. The broker requests Contents write for auto-merge and supports an optional organization Projects grant.

## Why

A static installation token expires after an hour. A personal token cannot publish performance check runs as the App.

## Decisions

Only the founder UID can request these tokens. The broker keeps the key and selects the installation and permissions. An explicit `FOREMAN_GITHUB_TOKEN` continues to take precedence.
