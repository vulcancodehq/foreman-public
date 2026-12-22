# feat(authority): cap role retries per issue lineage

## What changed

Autonomous role bindings allow diagnosed retry extensions with a default cap of 2 per issue lineage. Founders can set a positive `--retry-cap`; authority show reports the resolved cap. Replacements and replacement bindings retain spending, while unrelated issues have separate budgets.

## Why

Long-lived role authority needs finite retries without a shared allowance that drains across every issue. Individual grants retain their existing lifetime allowance and receipts.
