# fix(pair): tolerate visual QA implementation details

## What changed

Visual QA records layout-preserving responsive drift, font size differences of at most 2px, decorative neutral tones, equivalent date and number formatting, and loading bar sizes in notes. Broken layout, semantic colour, wrong icons or copy, changed fields and placeholder structure continue to block.

## Why

Cosmetic differences accepted by the founder were costing implementation rounds. Deterministic routing preserves the observations for review without blocking on those details, while stored assessment and publication formats stay unchanged.
