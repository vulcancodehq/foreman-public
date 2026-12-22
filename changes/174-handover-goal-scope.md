# feat(handover): scope the queue with goal selectors

## What changed

Handover accepts plan's goal selectors and applies them to ready, refinable and founder queue items.

## Why

Coordinators working under one goal need a focused Queue while retaining repository-wide operational state.

## Decisions

The Queue heading and JSON shape remain unchanged; pause state remains repository-wide.
