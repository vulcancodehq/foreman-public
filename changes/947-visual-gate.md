# feat(qa): gate visual changes on independent approvals and verified evidence

## What changed

Add the QA account's deterministic `gate` helper and versioned answer. Publish one `Visual QA` check per head from App-pinned reviews, Pair status, Foreman classification and locally verified publication receipts. Serialize PR evaluations and refuse changed inputs before publication.

Add `foreman visual-gate` to refresh classification and invoke the QA helper through the existing lane boundary. Distribute the command/schema to both hosts and document account pins, pending/failure outcomes and rollout limits.

## Why

UI merges need independent current-head approvals and complete inspectable evidence. Non-UI work requires reviewer approval and Pair success without a nonexistent QA round. Explicit invocation refreshes state until watch integration; live branch rules remain separate.
