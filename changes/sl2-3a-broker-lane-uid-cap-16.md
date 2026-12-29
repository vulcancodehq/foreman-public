# fix(brokerd): raise per-UID lane connection cap to 16

## What changed

`foreman-brokerd` now admits 16 concurrent connections per lane UID by default instead of 4. The 17th is still refused. The global cap (64), the non-lane per-UID cap (16) and the enforcement logic are unchanged.

## Why

Live v0.337.0 telemetry recorded 260 refused connections on the primary lane account at the cap of 4, and its peak connection count could not rise above that cap.
