# fix(reviewerd): require structured output and restore inline review comments

## What changed

`foreman-reviewerd` passes its output schema to Codex and Claude, as it already did for Antigravity. Both schemas list every property as required, which OpenAI strict mode demands.

Posted reviews put each finding on its diff line, with the finding ID and severity. A finding outside the diff stays in the review body with its location. The body ends with the reviewer model and effort.

Only a posted review counts toward `max_rounds`. A job whose review was posted before its check run failed counts, and its result keeps the review URL.

## Why

Nothing told Codex to answer in JSON, so about half of its reviews came back as prose and failed with `backend_error`. The Rust rewrite also dropped inline comments and the reviewer footer, and let failed or stale jobs use up the round limit.

## Decisions

An answer without a valid verdict still fails the job, and a JSON example quoted inside prose is never read as the answer. Codex reads its schema from a private per-job file in the reviewer's state directory, outside the PR checkout. GitHub's comparison of the reviewed commits decides which lines take a comment, because one line outside the diff makes GitHub reject the whole review. When that comparison is unavailable, all findings go in the body. A review over GitHub's size limit shortens its text before it drops a finding, and says how many it dropped. Round numbers stay unique, so a retry takes the next number.
