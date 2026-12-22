# feat(pair): resolve repository Pair settings from foreman config

## What changed

Added a `pair` layer to the repository contract and made it take precedence when Foreman resolves implementer settings. Lint reports conflicts with merge policy.

## Why

A founder can set a repository's lane model and effort in `.github/foreman.yml` without maintaining a separate `.pair.json`.

## Decisions

Foreman reads only the four Pair keys it uses. Other snake_case keys are accepted for the later lane handoff.
