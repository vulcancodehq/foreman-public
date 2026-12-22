# fix(pair): give the QA assessment backend its account USER

## What changed

The QA assessment's Claude backend environment now also carries `USER` and `LOGNAME`, set from the helper process's own account (`os.userInfo()`), next to `HOME`, `PATH`, `LANG` and `TMPDIR`.

## Why

On macOS, Claude Code finds its keychain login by account name. The QA helpers start from `env -i`, so the backend had no `USER`. Claude answered "Not logged in" and exited 1, and every founder-channel assessment failed with "QA assessment helper failed", blocking the pilot repository's required Visual QA check.

## Decisions

- The value comes from the process identity, not inherited environment, so a caller cannot name another account.
