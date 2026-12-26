# feat(refine): tighten routine draft guidance and log verifier-only catches

## What changed

- Drafters specify contracts, boundaries, interfaces and observable behaviour, and leave internal decomposition to the implementer. Every required marker, coverage row and kept choice stays. Verifiers accept a concise draft that omits internal steps.
- `foreman-coordinatord` logs one event for each verified draft. It counts the files that only the verifier named, and says which gate, Visual QA or migration, only the verifier reached.
- `foremand` logs one event for each draft that `refine --apply` reviews, live or as a dry run.
- The events hold counts, fixed words, issue numbers and booleans only.

## Why

Prescriptive drafts constrain the implementer. The value of independent verification must be measured before any decision to change it.

## Decisions

- Touches are compared by file, without `#symbol`, because a verifier often names the whole file of a drafted symbol. Spellings such as `./a` and `a` are one file, and an entry without a file is not counted.
- Each gate is judged apart. `verifier_only_visual_gate_hit` and `verifier_only_migration_gate_hit` are true if the verifier's touches reach that gate and the drafter's do not. `verifier_only_gate_hit` is true if either is. The gate that holds a lane is unchanged.
- `foreman-coordinatord` applies drafts through the same `foremand` call as an interactive session. It runs only on a PR-only host, so `foremand` logs `coordinator_route` as `unattributed` there and as `interactive_roles` elsewhere.
