# fix(lint): keep verification leaves exempt after sibling effects close

## What changed

Human verification leaves remain exempt from `epic-verification-missing` when a native local blocker is a closed sub-issue of the same Epic. The contract now describes how closed sibling references preserve verification ordering.

## Why

Once effect leaves close, their human verification leaf still waits for a post-release observation. Its own effect wording should not trigger a request for another verifier.

## Decisions

Use the Epic hierarchy's closed references without fetching closed issue bodies. Unordered human production changes, cross-repository blockers and blockers outside the Epic retain their existing findings. Rule severity, contract version, schemas and the filing finish gate stay unchanged.
