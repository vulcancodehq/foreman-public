# feat(pair): recognise vertically shifted pre-existing visual findings

## What changed

Visual QA checks unchanged finding regions at the head coordinates and then at vertical offsets up to 64 pixels in either direction in the same named, same-sized merge-base capture. Fresh assessment and stored validation use the same rule.

## Why

Adding or removing content above existing design debt can move it without changing its pixels. Those findings remain warnings while changed content still fails the gate.

## Decisions

Keep exact decoded pixel equality and the same x coordinate. A zero-offset match wins; otherwise require exactly one matching offset and keep ambiguous matches failing. Keep evidence ids and head regions unchanged without storing offsets.
