# refactor(foremand): split refinement and measurement handlers

## What changed

Refinement accepts both YAML fence styles and preserves surrounding issue text during refresh. Drafting briefs load the lane note and production gates from the pinned default-branch commit. Apply checks for an existing design before suggesting a filing command and refuses when the default-branch SHA is unavailable or invalid.

Measurement validates observations against the contract schema, reports precise field paths, rejects zero commit SHAs and non-finite numbers, and hashes parameter sets as canonical JSON. Publishing a verification issue reads its accepted budgets from the merge commit. Confirm tickets bind to the matching verification `Root:` record. After two qualifying failures, confirmation files a Bug under the declared `on_fail` policy and links it as a blocker of the verification issue.

## Why

Separate parsing, validation, durable ticket transitions and publication so each rule can be checked at the boundary that enforces it.

## Decisions

Keep the existing RPC entry points and use the contract's typed lanes, observation schema and performance judge. A regression test covers the existing claim expiry recheck after live reads.
