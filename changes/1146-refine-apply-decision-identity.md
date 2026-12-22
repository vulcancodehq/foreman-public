# fix(refine): preserve distinct decisions and skip nested copies

## What changed

Refine apply filters decisions nested in draft Choices made alongside explicit Decisions entries, preserving each new decision once and reporting skipped copies in both dry-run and live output. Repeated new draft entries are collapsed only when their heading text is identical; distinct new headings with overlapping or missing titles are preserved.

Decisions without a `D<n>` author token compare normalized titles as word subsequences, so distinct same-date, same-author decisions are written while shortened copies remain duplicates. Identified decisions retain their existing identity rule.

## Why

Copied nested decisions could be duplicated in issue bodies, while a different decision from the same date and author could be silently dropped.

## Decisions

Follow the coordinator’s D1 word-subsequence rule: lowercase titles, collapse whitespace and strip trailing punctuation. A missing title matches, and a new summary contained as an ordered word subsequence of an existing one is treated as a copy and reported as skipped.
