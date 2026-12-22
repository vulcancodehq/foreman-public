# feat(coordinator): cut coordinator context overhead across skills, refine, and daemon RPCs

## What changed

Coordinator startup reuses the plan from `bootstrap` and reads rare playbooks when needed. The skill installer omits the CI enforcer inventory. Refinement writes briefs to private local files on request and sends draft verification to a separate read-only subagent. Live apply shows a summary, with full diffs available on dry runs or with `--diff`. CLI JSON defaults to compact output, and `bootstrap` and `status` return repository metadata without sync internals or raw configuration.

## Why

Coordinator startup and each refinement were carrying repeated plans, briefs, diffs, and repository configuration through the conversation. A startup byte budget now checks the rendered skills for all three hosts.

## Decisions

Use `FOREMAN_PRETTY_JSON=1` for indented output. Brief file metadata includes the default head and the existing lane base when available.
