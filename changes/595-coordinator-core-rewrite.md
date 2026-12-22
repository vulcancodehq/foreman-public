# feat(skills): render explicit coordinator workflows per host

## What changed

Render Foreman skills at install time into separate Claude and Codex trees, with explicit invocation metadata and content-based staleness reports. Preserve operator-owned skill entries and migrate package and canonical links to their host's rendered tree.

Consolidate coordinator guidance around named anchors. Validate each rendered skill for repeated prohibition sentences, positional references and broken local anchors. Retire closed pending enforcer references and make Codex entry discovery reflect explicit-only skills.

## Why

A coordinator should read one specification of judgement over CLI results with its host's syntax. Separate renders remove host branches from prompts and prevent specialists from bypassing deliberate entry selection.

## Decisions

Keep the source skill directories in the package. Render and compare in memory for dry runs; publish changed trees through sibling staging directories. The coordinator permits read-only `gh api` calls, and model-written body edits retain previews at their owning durable-writes anchor.
