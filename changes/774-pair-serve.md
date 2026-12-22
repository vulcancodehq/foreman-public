# feat(pair): run the review lifecycle in a delegated reviewer account

## What changed

Pair gains `serve`, which reads one JSON request on stdin and runs one of `review`, `wait`, `status`, `result`, `respond`, `discuss` and `cancel` against the serving account's own clone. Serve takes every setting from the serving user's config only, builds each backend's environment itself with the Claude credential from the broker and `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1`, and gets reviewer App tokens from the broker instead of a PEM. Each served request appends a line to a usage log. With `reviewer_runner` and `reviewer_user` set in the user config or launcher config, the lane's seven commands forward through `sudo -n -u <reviewer_user> <reviewer_runner>` and print the same output and exit status. The config schema gains `reviewer_runner`, `reviewer_user`, `broker_runner` and `broker_user`.

## Why

A lane on a fallback route could not authenticate the reviewer, and a lane could edit its launcher file or `.pair.json` to change which model reviewed its own work. The reviewer now runs as another account that the lane can only trigger through one fixed command (#771 D3).

## Decisions

Serve ignores the launcher's `implementer_attribution: off`, because every setting comes from the serving user's config. The request's optional `workspace` keys state so lanes that share a repository keep separate jobs.
