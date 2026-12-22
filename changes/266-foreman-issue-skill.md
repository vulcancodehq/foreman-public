# feat(skills): add a foreman-issue skill that files a contract-conforming issue on request

## What changed

Add the packaged `foreman-issue` skill for Claude Code and Codex. It resolves context, reads fetched config and code, checks duplicates, previews and dry-runs a single draft issue, then files only after founder confirmation. Native relations and repairs use the same gates, and lint checks the new issue.

## Why

Founder-requested issues should conform before reaching coordinator refinement, without forcing them into an unrelated milestone.

## Decisions

Record the founder's option (a) in the design record and narrow the issue-driven boundary to permit single requested issues. The skill allows implicit invocation while keeping every write behind confirmation. Text tests cover the prescribed flow; live host selection and model adherence remain unproven until founder use.
