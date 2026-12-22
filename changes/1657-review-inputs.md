# fix(reviewerd): review against the rubric and the PR's stated intent

## What changed

`foreman-reviewerd` sends every review the packaged rubric, the PR title and description, and each linked closing issue with its filed Goal and Done when and its parent Goal. Text from the PR, its issues and the caller is delimited as data. The posted review names the context it included. When the diff is cut, the reviewer is told.

Findings carry a `category` (`defect` or `divergence`), and the daemon numbers them `<round>.<index>`. A divergence is always blocking, a review with a blocking finding never approves, and a `comment` without findings becomes `approve`.

## Why

The Rust reviewer saw only the diff and PR metadata, so it judged severity by itself and missed unmet acceptance criteria.

## Decisions

- The rubric is built into the daemon. It cannot come from a PR, always matches the output schema, and needs no installation step. `AGENTS.md` records this exception to the `packages/` import rule.
- The rubric uses the daemon's severities and field names. `category` is the only new finding field.
- Codex no longer loads `AGENTS.md` or `AGENTS.override.md` from the PR checkout by itself, because a PR could add instructions for its own reviewer.
- A linked issue that the reviewer App cannot read does not stop the review; the posted review counts it. Any other GitHub failure fails the job without using a round.
