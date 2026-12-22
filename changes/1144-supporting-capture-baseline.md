# fix(pair): match merge-base findings with supporting captures

## What changed

Visual QA now matches findings citing exactly one full-viewport screenshot against the merge-base even when they also cite supporting captures. Stored validation accepts the same evidence shape.

## Why

Counting supporting captures as viewport screenshots prevented unchanged findings from being reported as pre-existing. The comparison still requires pixel-identical regions and excludes findings citing multiple viewports or no viewport.
