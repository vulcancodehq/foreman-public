# docs(rfc): check in zero-touch E2E autofix diagnostics, deduplication, and inspection RFC

## What changed

Checked in `docs/rfcs/2027-01-02-zero-touch-e2e-autofix.md` and indexed it under `## RFCs` in `docs/README.md`.

## Why

Record the independently verified findings and settled Proposal 1 specification (raising `FailedRefine` inspection limits and the `inspect` client read-frame ceiling) alongside the deferred follow-up boundaries for external diagnostic capture and multi-suite deduplication.

## Decisions

- Adopted Option A for Decision 1 (`MAX_DETAIL_BYTES = 4_096`, `MAX_DETAILS = 10`, `ControlOp::Inspect` client `max_read_frame_bytes = MAX_CONTROL_FRAME_BYTES`, preserving `v: 1` and fixed-grammar `notify.rs` alerts).
- Adopted Option C for Decision 2 (30-day observation window before multi-suite deduplication) and deferred external diagnostic capture and `.github/foreman-e2e-cycle-guidance.md` updates to a follow-up so only Proposal 1 is filed from this RFC.
