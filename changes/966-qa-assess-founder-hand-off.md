# feat(qa)!: hand assessment evidence to QA only from founder Foreman

## What changed

Split protected QA serving into lane and founder channels, add bounded founder assessment and lane publication transports, and verify the optional founder helper with doctor. Document the separate wrapper, sudo rule, trusted-copy updates and remaining replay-evidence risk.

## Why

Lane-supplied evidence cannot establish independent QA. The founder hand-off follows #958 D1 and removes the lane-boundary request limit for the #959 replay pipeline.
