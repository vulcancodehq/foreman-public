# feat(pair): route merge planning and landing through both reviewers

## What changed

Merge planning reports outstanding roles and evidence. Landing waits for pending QA within its existing budget, distinguishes QA outstanding from CI failures, and the lifecycle repairs QA findings through continued full reviews within existing rounds and wait budgets. Both hosts document the same outcome and hand-back semantics.

## Why

Visual findings require repairs and fresh independent QA on the replacement head. Sending them to CI reruns cannot resolve them.

## Decisions

Reuse the shared QA reader and evaluator. Enforce outstanding QA only where Visual QA is an actively required check; retain advisory shadow policy, standalone behaviour and the external-disarm outcome. Keep finding history and acceptance references on GitHub.
