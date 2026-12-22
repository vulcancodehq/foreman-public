# feat(pair): capture rendered fonts as Visual QA evidence

## What changed

Recipe measurements accept `property: "fonts"` to capture rendered font families and their web or system origin across up to 64 matching elements. Declared captures retain this evidence in the initial replay. Assessment accepts the font array and lets it support a full-viewport screenshot.

## Why

Pixels alone cannot distinguish a bundled typeface from a locally installed copy. Capturing the browser's font usage gives the reviewer evidence for acceptance details about font origin and loading without an inspection session.

## Decisions

Use Chromium's platform font usage rather than computed font stacks, de-duplicate entries and release the CDP session on success or failure. Keep screenshot coverage requirements unchanged. The synthetic suite does not establish font-origin reporting on the pinned real browser. Update Pair copies that capture or validate this measurement together because older schemas reject it.
