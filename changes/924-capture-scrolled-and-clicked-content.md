# feat(pair): capture scrolled and clicked content in visual QA

## What changed

Reviewed replay checks can declare named container scrolls and clicks. Screenshot requests can combine those names and a region, with click-before-scroll execution, restored scroll offsets and persistent click state. Assessment exposes the reviewed names within its existing inspection caps and retains the captures as supporting evidence.

## Why

Visual review needs evidence of content below a container fold and content revealed by an interaction, without accepting reviewer selectors or scripts.

## Decisions

Keep both serialized schemas at version 1 with optional fields. Supporting captures do not certify full-viewport coverage or enter deterministic reference comparison.
