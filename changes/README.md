# Change fragments

Each lane adds one Markdown file to its issue-closing PR: `changes/<issue>-<slug>.md`, where `<issue>-<slug>` is the branch name without `<type>/`. This keeps concurrent lanes in separate files. Git history and the fragments record what merged and why.

Use the PR title as the first line, then write a few lines under each required heading. Include `Decisions` only when the PR made a decision.

```markdown
# feat(example): add a useful change

## What changed

Describe the behavior or contract that changed.

## Why

Explain the reason for the change.

## Decisions

Record any implementation decisions made in the PR.
```

Lint checks only that an issue-closing open PR includes a Markdown file directly under `changes/`. It does not validate the filename or contents. Fragments added since the previous release form that release's `CHANGELOG.md` section and GitHub release notes.
