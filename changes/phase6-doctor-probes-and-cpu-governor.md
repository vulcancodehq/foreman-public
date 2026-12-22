# feat(doctor,supervision): add doctor health probes and zero-subprocess CPU load governor

## What changed

Doctor checks the installed macOS launchd plists for background process type, uses the lane stop helper to verify sudo access, and warns about recent failures that prevented a lane process from starting. Status includes the failure summary and the governor's CPU load readings.

## Why

Background scheduling, a broken stop helper and provisioning failures could go undetected by doctor. The governor could admit work when the host was already CPU-saturated.

## Decisions

The failure summary covers the previous 24 hours and excludes intentional cancellations. The governor combines memory pressure with one-minute load per available CPU core. Its configurable defaults warn at 1.5 and become critical at 2.5.
