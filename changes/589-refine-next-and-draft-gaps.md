# feat(refine): drive candidate selection and draft shape checks from the CLI

## What changed

Added read-only `refine --next` with wake inputs, canonical draft paths and refresh or redraft dispositions. Apply reports structural gaps and refuses incomplete drafts. The coordinator delegates candidate accounting and structural acceptance to the CLI.

## Why

Mechanical selection and draft shape checks were repeated in coordinator prose. Sharing current plan inputs preserves planning parity while keeping content review with the coordinator.
