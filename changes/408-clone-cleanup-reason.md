# fix(lanes): report why lane clone cleanup fails

## What changed

Failed clone cleanup reports the boundary exit status and a short cause without raw stderr. Timeouts report the terminating signal. The output directs startup failures to doctor and explains that pending cleanup retries on the next verify.

## Why

The generic failure hid the removal cause and pointed to doctor even when setup checks could not diagnose it. Synthetic tests cover boundary emission, failure parsing and retrying the same merged PR through completion.
