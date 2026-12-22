---
name: config
description: Show Pair settings and roles, or update user Pair settings.
---

Run the native `pair` binary on `PATH` from the consumer repository: `pair config show` (default with no arguments), `pair config get <key>`, `pair config set <key> <value>`, or `pair config unset <key>`, with optional `--config <path>`, `--cwd <path>`, and `--json` (accepted before or after the subcommand). Keep the consumer repository as the working directory so `pair config` can read its `.pair.json`. Quote all arguments safely and show the output or error without changing its meaning.
