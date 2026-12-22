# fix(refine): preserve carried decision subsections

## What changed

Refinement apply accepts recorded decision questions, answers, and resolution markers carried in the draft. Compact apply output reports how many decision subsections were kept and added.

## Why

The drafting brief asks drafters to carry recorded decisions. Apply rejected some of those headings and callers needed the full diff to check preservation.

## Decisions

Same-date questions are matched by question ID. Only dated decisions can be added by apply. Decision counts are optional in output format 1 and appear in compact output.
