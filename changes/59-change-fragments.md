# feat(contract): record issue changes in PR fragments

## What changed

The control issue holds only the pause label. The migration template now explains that role. The contract derives status and the founder queue on demand, and asks issue-closing PRs to include a change fragment. Lint warns when an open, linked PR has no fragment.

## Why

Fragments put change history under version control in the same review as the work, while the pause switch remains available through a GitHub label.

## Decisions

The warning checks for a Markdown file directly under `changes/`; it does not validate the branch-derived name or document format.
