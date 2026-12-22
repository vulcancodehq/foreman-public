# perf(authority): share and parallelize readiness goal reads

## What changed

Readiness shares missing goal issue reads across its requested goal and stored grants for one run. Goal resolution reads missing hierarchy levels in parallel, in chunks of eight.

## Why

Serial reads and repeated reads of shared closed ancestors delay coordinator readiness.

## Decisions

Cache promises, including nulls and rejections, only within one readiness call. Keep traversal validation and error ordering in the existing depth-first walk, with fetched outcomes held separately until needed.
