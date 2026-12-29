# fix(visual-qa): preview companion pairing in refinement and surface screen rejection diagnostics

## What changed

- `refine apply` refuses a draft that touches a generated acceptance companion without an associated `checks.json`, and names each touch that is not an acceptance input. It warns when a draft touches `.github/foreman.yml`, and when the default branch holds no evidence that Visual QA could assess for the draft.
- A withheld `Visual QA classification` names fixed codes, such as `missing_reference` or `unmatched_companion`, in its summary and reasons. Paths and details stay in the daemon log.
- An unchanged rejection is logged once until it recovers. Inputs that were refused are read again only after a backoff.

## Why

A pull request could wait for hours behind `neutral: ui_paths_touched` with no cause, while the daemon logged the same historical rejection on every pass.

## Decisions

- A companion still needs a changed associated `checks.json`. Refinement and classification share one pairing rule, and neither runs a generator.
- Only defects of pinned inputs are held between retries. Authority and the exact-head Pair review are read on every pass.
- A draft that touches only `.github/foreman.yml` gets a warning, because a refusal would make policy issues impossible to refine.
