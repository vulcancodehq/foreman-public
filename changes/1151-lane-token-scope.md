# fix(doctor): load lane token probe asynchronously

## What changed

Doctor loads the lane token scope probe with dynamic import and reports whether an unavailable probe failed at the broker token request, module load or repository read.

## Why

The probe used require on an ESM graph with top-level await, so it could never verify lane token scope. Its discarded error obscured the cause.
