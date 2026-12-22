# feat(pair): judge declared data content by presentation

## What changed

Visual QA scenarios can declare data-bound content by id, kind, location and optional allowed values. Verified value differences become notes only when code confirms a unique declaration, preserved presentation and any value restriction. Presentation defects and undeclared differences retain their existing routing.

## Why

Seeded values and avatar tints can legitimately differ from the reference while their presentation remains correct. Explicit declarations prevent these differences from becoming blocking findings without hiding presentation defects.

## Decisions

Keep captures, merge-base comparisons and stored assessment schemas unchanged. Scenarios without declarations use the existing model schema and prompt. Duplicate ids receive no tolerance. Deploy the updated Pair to the QA runner before a repository declares the field; older Pair schemas refuse it.
