# refactor(daemons): retire compatibility shims and eliminate strict clippy debt

## What changed

Foremand and QA callers use typed requests for route resolution, harness invocation, lane resume, and evidence operations. Foremand and foreman-qa now pass strict Clippy with zero warnings.

## Why

The typed requests make call sites explicit. Regression coverage protects pending replies at the pagination limit, the original reviewer migration checksum, and loading relay configurations that still contain `git_base_url`.
