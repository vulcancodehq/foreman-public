# feat(pair): tolerate visual spacing and size drift up to 8px

## What changed

Visual QA records verified spacing, offset, margin, padding and size drift of 8px or less in notes. Larger or unmeasured drift and position, element, content, icon and layout discrepancies keep blocking regardless of severity.

## Why

Small pixel differences should not consume implementation and review rounds when a person would accept them.

## Decisions

Use a fixed inclusive 8px threshold after evidence validation. Model-reported kind and magnitude drive deterministic routing and are removed before storage, preserving existing publication and gate interfaces.
