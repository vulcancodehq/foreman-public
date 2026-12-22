# fix(pair): abort held requests before replay cleanup

## What changed

Visual QA replay removes any remaining request rules and aborts their held requests before stopping tracing and closing the browser. A failed wait keeps its original timeout outcome, and cleanup emits no synthetic release evidence.

## Why

A failed capture could stop before its release steps, leaving browser close blocked on held requests and replacing the original failure with `cleanup_failed`.
