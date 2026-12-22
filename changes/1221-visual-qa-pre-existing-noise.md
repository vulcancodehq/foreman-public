# fix(pair): tolerate rendering noise in pre-existing Visual QA findings

## What changed

Merge-base finding regions match when at most floor(1%) of their pixels differ and no RGBA channel differs by more than 16 levels. Fresh assessments and stored-report validation use the same comparison. The head coordinates keep priority; shifted matches still require a unique placement within 64 vertical pixels.

## Why

Minor rendering noise in unchanged UI could keep pre-existing findings blocking. The deterministic tolerance exempts those findings while visible changes and ambiguous shifted matches remain blocking.
