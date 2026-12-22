# fix(lanes): extend Claude background wait and diagnose expiry

## What changed

Claude launches, resumes and notice deliveries receive a fixed 30-minute background wait, including isolated lanes. Resume recognizes the host's terminal expiry diagnostic when no valid result exists, reports timestamped evidence and supplies a correction to inspect and reuse partial work. Repeated expiries still require a reasoned override.

## Why

The host's ten-minute default stopped background helpers before implementer lanes could finish and write their results.

## Decisions

Use `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=1800000` for Claude only. Derive expiry from stderr without changing persisted state, retry budgets or host-failure accounting; valid results and higher-priority failures retain precedence.
