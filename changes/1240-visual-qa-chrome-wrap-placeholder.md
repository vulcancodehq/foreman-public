# fix(pair): settle visual chrome, wrapping and placeholder tolerances

## What changed

Visual QA records control shadow, border and neutral-fill differences as notes when apparent state is preserved. Text wrapping becomes a note only for confirmed tolerated font size or width drift without truncation, clipping or overflow. Loading placeholder fill, gradient, shimmer and animation become notes. Missing and extra dividers keep blocking, as do apparent-state changes and broken wrapping.

## Why

These rules settle the remaining control, wrapping, divider and placeholder findings after the existing human visual tolerances, using deterministic discrepancy routing rather than prompt guidance alone.
