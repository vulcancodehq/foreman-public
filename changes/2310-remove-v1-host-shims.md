# refactor: remove retired v1 host and CLI shims

## What changed

- The lane `gh` wrapper step manages only `~/.local/bin/gh`. It no longer looks for or removes `~/.local/bin/git-remote-foreman-relay`.
- `foreman-relayd` refuses a `relayd.json` that contains `git_base_url`, like any other unknown key.
- `foreman` and `pair` no longer read `FOREMAN_DAEMON_SOCKET`. Use `--socket` (`--foremand-socket` in `pair`) or `FOREMAN_SOCKET`.
- The Pair config keys `harness`, `model`, `effort` and `single_verify` are refused as unknown config keys, without a separate retirement message.

## Why

These branches supported the v1 stack. Foreman v2 no longer produces or uses them.

## Decisions

- Before rolling out, confirm that no active host has `git_base_url` in `relayd.json`, a `~/.local/bin/git-remote-foreman-relay` file, or a launchd plist or shell profile that sets only `FOREMAN_DAEMON_SOCKET`.
