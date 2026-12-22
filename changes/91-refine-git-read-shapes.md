# fix(refine): use sandbox-safe Git reads in coordinator prompts

## What changed

The coordinator skill and refinement drafting prompt now give Git read commands accepted by the session sandbox, including a way to list a committed directory and search for a flag-shaped phrase. A regression test guards both instruction files against unsupported Git commands.

## Why

The first live refining episode logged permission denials for tree listing and Git reads invoked with unsupported arguments.
