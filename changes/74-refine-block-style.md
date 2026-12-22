# fix(refine): write new Foreman blocks in block-style YAML

## What changed

New Foreman sections written by `refine --apply` use block-style YAML. A regression test checks the exact block with a long run surface.

## Why

The empty YAML flow map used for a missing section made the entire new lane appear on one line.

## Decisions

Clear the flow setting only when the issue has no existing Foreman fence, leaving existing block formatting and comments alone.
