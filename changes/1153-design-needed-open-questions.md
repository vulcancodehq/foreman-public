# fix(refine): report design-needed alongside other open questions

## What changed

`foreman refine --apply` and its dry run report the `design-needed` or `design-needed-existing` gap for every `Design needed:` line, even when the draft also has other open questions. Those questions keep the ordinary open-question refusal next to it, and nothing is written. The drafting brief tells the drafter not to add a separate scenario-coverage question for an element it already marks `Design needed:`.

## Why

During #1133, the drafter for a pilot repository issue marked the gallery modal `Design needed:` and also raised a founder call about scenario coverage for the same modal. Apply refused with only the generic open-questions finding, so a coordinator would have parked the issue as a founder decision instead of filing its design.

## Decisions

Report the design gap in addition to the open-questions finding, not instead of it, so the refusal still happens before any write.
