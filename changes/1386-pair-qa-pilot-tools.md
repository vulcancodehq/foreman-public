# refactor(pair)!: delete unused Visual QA pilot tools and legacy receipts

## What changed

Pair no longer ships `qa-repair`, controlled inspection sessions (`qa-replay session` and the assessment's `--source`, `--recipe` and `--playwright` options) or v1 and v2 QA receipts. `validate` refuses an old receipt, and publication, the gate and `status-qa` treat it as missing. Assessments without a session behave exactly as before.

## Why

The live Visual QA pipeline never reaches these tools, and Pair has written only v3 receipts since 2026-11-08.
