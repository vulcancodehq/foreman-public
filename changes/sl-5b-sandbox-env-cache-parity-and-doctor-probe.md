# feat(sandbox): harden lane env/cache parity and single-sudo doctor probe

## What changed

- Every lane starts with `ZDOTDIR=/var/empty` and a UTF-8 `LC_ALL` default, and without `BASH_ENV`, `ENV` or `PROMPT_COMMAND`. `FOREMAN_SEATBELT_ACTIVE=1` is set only when the Seatbelt write-fence wraps the lane.
- `caches_root` now also holds `GOPATH`, `GOLANGCI_LINT_CACHE`, `XDG_CACHE_HOME`, `npm_config_cache` and `PLAYWRIGHT_BROWSERS_PATH`. None of them is added to `PATH`.
- `foreman doctor` has a `lane_environment` check. It covers `~/.zshenv`, the locale, cache access, a live `sandbox-exec` run, a write-fence without `caches_root`, and the PF anchor. It uses the one `sudo` call per account that doctor already made.
- `foreman-brokerd` logs each new peak of simultaneous connections per UID, and refusals at the per-UID cap.

## Why

A lane account's `~/.zshenv` leaked variables into lane shells. Go, lint, npm and Playwright caches failed with `EPERM` inside the write-fence, and doctor did not show the cause.

## Decisions

- The lane connection cap stays at 4 until the logged peaks show real contention.
- Playwright browsers must be installed once into each account's cache directory.
- Doctor cannot read the PF rules when the anchor has its usual mode `0600`, so it names the `pfctl` command instead of using root.
