# fix(refine): name the issue and repository in the drafting brief

## What changed

Fill the issue number and repository into the first command of the refine drafting brief.

## Why

The drafter can run the command as written without inferring its arguments from the JSON context.

## Decisions

Keep the stored prompt static and substitute its named placeholders when building the brief.
