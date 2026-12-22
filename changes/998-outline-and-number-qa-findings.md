# feat(pair): outline and number Visual QA findings

## What changed

Failed screens show stacked marked designs and captures with red outlines and matching numbers. Passing, blocked and inconclusive screens keep captures in the collapsed review details. Baseline difference regions can tighten drawn outlines without changing recorded findings.

## Why

Reviewers can locate each finding on the design and capture without opening individual crops or guessing which area the finding describes.

## Decisions

Use the existing PNG codec and built-in digit glyphs. Keep existing schemas and hosting, replace hosted discrepancy crops with marked captures, and retain older report compatibility.
