# fix(lanes): authenticate Claude-harness lanes with a lane subscription token

## What changed

The lane boundary passes `CLAUDE_CODE_OAUTH_TOKEN` from the lane's mode-600 `model-env.json` to Claude-harness lanes on the primary route. Codex lanes and OpenRouter routes never receive it. Doctor's new `lane-claude-auth` check runs `claude auth status` as the lane user when the implementer or designer harness is Claude, and reports a missing login with the `claude setup-token` fix. A lane that ends with the Claude host's `Not logged in` error is recorded as host failure kind `not_logged_in` instead of a charged attempt.

## Why

The lane account has no GUI session, so it has no keychain and `claude auth login` cannot save a login. Since #789 the boundary passed no Claude token, so the first Fable design lane exited at once and used up an attempt.

## Decisions

The lane mints its own token with `claude setup-token`, separate from the broker-held reviewer credential. Doctor checks only that a credential is present, not that it is valid. `not_logged_in` neither marks a route nor continues a PR.
