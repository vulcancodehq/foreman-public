# feat(coordinator): keep refinement draft reads in subagents

## What changed

The coordinator hands off refinement briefs and drafts by path. The verifier returns disputed points and open questions, and a dedicated subagent makes any small draft corrections once per candidate per wake.

## Why

Reading briefs, drafts and code and editing drafts in the coordinator session consumed most of the context in the measured refinement pass.

## Decisions

Use the verifier's verbatim question list for rulings and compact apply previews for validation. A failed correction or corrected preview ends the candidate for the wake.
