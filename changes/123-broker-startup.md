# fix(coordinator): verify broker startup and expose episode results

## What changed

Codex receives the restricted coordinator configuration as explicit overrides, verifies its real MCP tool inventory and brief read before a turn, and must read the brief through the broker during its episode. Startup failures, broker failures and failed turns cannot pass merely because the process exits zero. Run and status expose bounded, token-redacted final summaries and failure reasons for both hosts. Older session records remain readable.

## Why

Codex 0.158.0 ignores the selected profile when `exec --ignore-user-config` is supplied. The released invocation consequently skipped both the required broker and the profile's model/provider and permission settings. Configuration-text checks and doctor could not detect this.

## Decisions

Keep user-config/rules isolation and the existing broker permission boundary. Supply settings explicitly, including to drafting children; remove unsupported `tools.view_image` and `agents.enabled` settings and retain their disabled feature equivalents. Preflight uses an ephemeral app-server thread with no model turn or tracker operation. Summaries are host final messages, not proof that an action succeeded; tool payloads and reasoning remain private. No live pilot run or paid model episode was performed.

## Validation

`pnpm check` passes. `FOREMAN_CODEX_INTEGRATION=1 node --test test/codex-discovery.test.ts` exercises installed Codex 0.158.0 against source and compiled brokers: successful coordinator and child discovery/read, missing command/draft, failed brief read, and missing executable. The actual restricted exec argv refuses a missing required broker before a model turn. CI installs that exact CLI for the same local regression check. Synthetic session tests cover zero-exit failures, both hosts' summaries, split-token redaction, payload exclusion, startup cleanup, terminal/JSON output and status.

Pair round 1 found inherited MCP credentials in override argv and unrelated user config affecting the strict preflight. Omit unrelated MCP definitions, translate literal provider bearer/header credentials to environment-backed settings, and load the probe settings from a mode-0700 temporary home with a mode-0600 config. Keep the live invocation's original authentication home. Regression coverage includes synthetic secrets, a tolerated unrelated user setting, and probe-directory cleanup.
