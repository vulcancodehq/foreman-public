# feat(diagnostic): prepare missing seeds for enrolled repositories

## What changed

Founder-owned per-repository enrollment enables startup and exact-commit pnpm seed preparation for live diagnostics and local PR checks. Previews and readiness reads stay read-only. Manual and automatic preparation share bounded ownership, validated staging and atomic publication; completed seeds are preserved. Batch cancellation stops subsequent repositories, and local PR checks hold preparation failures until an explicit retry.

## Why

Dependency changes should not require recurring founder maintenance once the repository is enrolled.

## Decisions

Immutable claim generations with process-start identity prevent delayed recovery from removing a successor. Preparation stays in the protected founder process; the diagnostic account continues to consume offline copies without credentials. PR checks prepare before their read-only probe, with a separate preparation cap.
