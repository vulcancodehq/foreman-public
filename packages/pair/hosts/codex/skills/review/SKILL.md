---
name: review
description: Queue or run an isolated review of a GitHub pull request with the configured pair reviewer.
---

Run the native `pair` binary on `PATH` from the consumer repository: `pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref>` with optional `--scope <full|follow-up|new-loop|rebase|ci-fix>`, `--loop-id <id>`, `--notes <text>`, `--failed-check <name>`, `--context-file <path|->`, `--wait`, `--timeout-ms <ms>`, and `--json`. Resolve missing `--repo`, `--head`, `--base`, or `--base-ref` from GitHub/Git when only a PR number is supplied, and pass all arguments safely quoted.

`pair review` talks to `foreman-reviewerd` over `reviewer.sock`, queuing asynchronously by default (pass `--wait` to block until completion). `foreman-reviewerd` enforces the reviewer model and effort from `/etc/foreman/roles.json` and uses the reviewer account's credentials and posting identity. CLI flags cannot override these settings. Show the output or error.
