---
description: Show pinned code and QA reviewer status and findings from GitHub.
---

Run the native `pair` binary on `PATH` using Bash from the consumer repository: `pair status-qa --repo <owner/repo> --pr <number> --head <sha> --base <sha> --json` (with optional `--founder` to query `qa-founder.sock` instead of `qa-lane.sock`). Resolve missing `--repo`, `--head`, or `--base` from GitHub/Git when only a PR number is supplied in `$ARGUMENTS`, and quote all arguments safely. Show the output or error.
