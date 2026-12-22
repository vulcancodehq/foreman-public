# feat(broker): mint scoped lane and reviewer tokens from a credential broker

## What changed

Adds the `foreman credential-broker` command. It reads one JSON request from
stdin and answers `lane-token`, `reviewer-token`, `reviewer-credential` or
`ping` for the caller named by `SUDO_USER`. Lane tokens are limited to one
allowlisted repository and the configured permission set; reviewer tokens are
limited to one repository with `pull_requests` and `checks` write plus
`contents` and `issues` read. The command refuses unknown kinds, malformed or
unlisted repositories and disallowed callers before reading a key or calling
GitHub, validates the configuration and secret files, and appends a usage log
line per request.

`mintInstallationToken` accepts an optional scope so the token request carries
`repositories` and `permissions`; existing callers keep the unscoped request.

`docs/commands.md` documents the command and protocol. `docs/setup.md` gains
the broker account, sudoers rules, fixed helper, `broker.json` and the lane
`gh` and Git credential helpers that request tokens from the broker.

## Why

A lane that holds the lanes App key can write to every repository in the
installation, and Pair reading the reviewer key from the same home lets a
hijacked lane post as the reviewer. Moving both keys and the reviewer
credential into an account that runs no model bounds each lane token to one
repository and the fixed permission set.
