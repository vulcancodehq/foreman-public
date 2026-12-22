# refactor(coordinator)!: delete the run command and its headless coordinator machinery

## What changed

Removed `run`, its broker and session code, scoped invocation enforcement, and `issue-edit`. Status now reports current repository work without session or goal fields. Doctor accepts any installed Codex CLI. Kept plan goal selectors and the interactive coordinator skill.

## Why

The founder starts an interactive coordinator session; the headless run path has no remaining caller.

## Decisions

Existing private `run/` state is ignored rather than deleted. `ghWrite` retains stdin support for issue #139.
