# fix(supervision): respect external auto-merge disarms

## What changed

Rearm and reconciliation refuse to arm PRs whose latest disable is external under the existing timeline classification, including during explicit environment recovery. CLEAN disarmed PRs still reach Founder notification judgement when a Re-arm notice was already delivered for the same attempt and head.

## Why

The grace period and notice history must not override an external decision to leave a PR disarmed. Lane-owned manual disarms retain their existing rearm and notice behavior.
