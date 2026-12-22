# fix(release): bound release history lookup output

## What changed

Publication and refreshed asset reconciliation read projected REST pages, retain draft visibility and refuse duplicate tags across the complete history. Hermetic regressions exercise large responses through the actual subprocess boundary and interrupted same-tag recovery.

## Why

Capturing every historical release and its notes exceeded the child-process output buffer, blocking publication and retries as history grew.

## Decisions

Keep the existing subprocess limit and command interface. Compute pagination from unfiltered page sizes, return only matching release fields, and preserve exact asset inventories and immutable publication.
