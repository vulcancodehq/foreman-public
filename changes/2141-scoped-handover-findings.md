# fix(handover): return newest goal findings and disclose truncation

## What changed

`foreman handover` and `foreman recovery-prompt` select findings in the goal scope before applying the 200-finding cap, and list them newest first. When more findings match, JSON sets `findings_truncated: true` and the Markdown ends its findings section with a `- Truncated:` line.

## Why

Handover read the 200 oldest findings in the repository and filtered them by goal afterwards. Once a repository held more than 200 findings, newer ones never reached handover or recovery prompts, and nothing said so.

## Decisions

- `findings_truncated` is optional and omitted when false, so output format 2 is unchanged.
- `foreman finding --list` keeps its ascending order.
