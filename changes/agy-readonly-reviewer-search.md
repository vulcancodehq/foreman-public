# fix(reviewerd): supply bounded tracked-file manifest for read-only agy reviewers

## What changed

Antigravity review prompts list changed paths first, then paths in directories changed or referenced by the diff. When space is limited, each directory gets a share of the available bytes and the remaining files get a reserved directory summary.

## Why

Antigravity reviewers can open individual files with `read_file`. The path list helps them find relevant files within the review deadline.

## Decisions

Foreman reads paths from the bare Git mirror and keeps shell commands denied. The path list is shortened first when the prompt reaches its size limit.
