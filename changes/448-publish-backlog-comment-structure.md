# refactor(workflow): replace two publish-backlog comments with test and catch structure

## What changed

Split held-lock and intentional-hold publication tests into independent harnesses. Return the shared unusable-findings gap directly from the parser catch and refresh the embedded stage.

## Why

Express the scenarios and error handling through structure, with a characterization test preserving all four unusable-findings results.
