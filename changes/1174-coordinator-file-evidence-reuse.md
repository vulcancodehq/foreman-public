# fix(github): reuse coordinator config and retain pinned file bodies once

## What changed

Coordinator processes conditionally revalidate the default-branch config, reusing its body on 304. Commit-pinned Contents reads retain one body without a second ETag copy.

## Why

Repeated config downloads spent core requests on every command. Duplicate pinned bodies consumed the shared evidence store's retention bound and could evict reusable files.

## Decisions

Keep the existing access partitions, freshness and retention limits. Bootstrap shares live access validation with its snapshot acquisition. Blob evidence from #1177 continues to own declaration and reference reuse. Fresh raw config readers retain their existing behavior.
