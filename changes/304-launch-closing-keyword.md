# fix(lanes): require a closing keyword in the launch prompt

## What changed

The launch prompt requires `Closes #<issue>` in the PR body with the lane's own issue number and explains that `Refs #<issue>` does not link.

## Why

Contract §7 requires a native closing link so Foreman can attach the PR to its issue. Stating the rule in the launch prompt gives every implementer skill the instruction.
