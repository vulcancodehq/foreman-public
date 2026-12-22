# fix(foremand): quote the lane base in design issue Foreman blocks

## What changed

The design issue writer now double-quotes the lane `base` and each `touches` path in the `## Foreman` block, so they parse back as strings.

## Why

An all-digit short SHA such as `1234567`, or an exponent-like one such as `12345e6`, parsed as a YAML number. The lane `base` then failed to deserialize and the new design issue was invalid instead of ready. `refine` already quoted the base.

## Decisions

Reuse refine's existing YAML scalar quoting helper rather than adding a second one. Quote `touches` too, since they are configured paths that can also look numeric.
