# feat(qad): select the Visual QA model from the roles file

## What changed

Visual QA selects its backend, model and optional effort from the root-owned `qa` role at the start of each assessment. `pair qa-ping --json` reports the effective selection and the state of the roles file.

## Why

Operators can switch the model and effort for the next Visual QA run with `foreman roles set qa`.

## Decisions

An absent file uses the legacy QA layers. An untrusted or invalid file refuses an assessment before requesting credentials. With a configured `qa` role, the system executable override applies when the selected backend matches `qad.json`'s backend.
