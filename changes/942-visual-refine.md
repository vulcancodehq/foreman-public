# feat(refine): enforce trusted visual scenario readiness

## What changed

Refinement briefs include trusted visual policy and scenarios when configured. Apply reports missing, invalid, unresolved and unvalidated visual scenarios through readiness gaps. The explicit --validate-visual flag runs Pair for live apply; dry runs preview without starting it or reading reference bytes.

## Why

UI implementers need their required accepted states before launch. Refinement now enforces the trusted scenario coverage already used by plan, while repositories without visual policy keep their existing behavior.
