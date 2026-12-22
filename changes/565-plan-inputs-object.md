# refactor(planner): pass plan() inputs as one named object

## What changed

The planner accepts a named `PlanInputs` object. All production and test callers pass their inputs by name, preserving planning results and defaults.

## Why

Named inputs remove positional placeholders and let callers supply only the planner inputs they use.
