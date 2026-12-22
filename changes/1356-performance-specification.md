# feat(contract): declare performance proof and durable workload budgets

## What changed

Repositories can declare trusted performance workloads with capture and measure argv and durable budgets. Issues can declare rooted measurement obligations, production confirmations and staging references under contract version 2. Lint validates these declarations; refine lists trusted workloads, checks matching performance and companion plans, and requires a live staging grant on both preview and apply.

## Why

Performance fixes need measurement proof without changing their issue type or treating a supporting measurement as proof of the whole production boundary. A Bug with unchanged results can retain its bug path with a performance plan and a results characterization plan.

## Decisions

Staged grant references are audit references. Apply accepts any live covering grant and names its id and revision. Measurement execution, PR budget equality enforcement and post-release verification remain with the measurement consumers.
