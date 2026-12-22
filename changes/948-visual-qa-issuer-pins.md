# feat(doctor): diagnose visual QA issuer pins

## What changed

Doctor checks the QA helper's served reviewer, Foreman and QA App ids against local identity configuration and validates every required Visual QA issuer. CI-profile diagnoses unpinned or incorrect QA issuers while preserving unrelated required contexts.

## Why

Operators need read-only evidence that Visual QA branch rules and the protected QA account agree before requiring the gate. Repositories without QA identity keep their existing reports; repositories without visual QA can leave optional gate pins unset.

## Decisions

The pin check accepts an optional trusted visual-policy flag from doctor because machine identity and required-check sources alone cannot identify a configured policy before gate enrollment. The flag defaults to false; live required Visual QA entries independently establish enrollment.
