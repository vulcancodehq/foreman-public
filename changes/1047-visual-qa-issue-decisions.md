# feat(visual): carry recorded issue decisions into Visual QA accepted differences

## What changed

Decisions recorded on a PR's linked issue now reach Visual QA as accepted
differences. Foreman reads the issue edit history, trusts a decision section
only when the Foreman App introduced it and the current body still contains
it, and appends it to the scenario's accepted differences before validation
and before replay. Each entry is `decision:<owner/repo>#<issue>:<D<n>>`
(or `C<n>` for a `## Choices made` bullet) with the decision text and a link
to its source.

The attestation `policy_digest` gains a `decisions` member, so adding or
changing a decision changes the attested `review_id` and the gate input
digest. The reviewer prompt records a departure covered by a `decision:`
accepted difference in notes rather than as a discrepancy.

## Why

QA findings were asking implementers to undo choices already recorded on the
linked issue. The only route was an acceptance-only PR and a founder bypass.
Trusted issue decisions remove that detour while keeping issue text out of the
reviewer's authority: only the Foreman App's edit history, assembled in memory
by Foreman, supplies accepted differences.

## Decisions

Trust is the Foreman App edit history (`userContentEdits` editor is the App's
`Bot` login and the section is unchanged in the current body). Unreadable or
over-one-page history, other editors, missing editors and an unresolved App
identity are treated as no decisions, which is today's behaviour. Decision
sets are capped at 32 entries and 16 KiB of reason text and dropped whole when
over.
