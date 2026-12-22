# feat(lanes): give each lane a short private temporary root

## What changed

Lanes get a private temporary directory with a nine-byte name in their account's workspace root. Cleanup still reclaims temporary directories left by older releases.

## Why

The documented workspace root leaves room for Unix socket paths used by lane tests on macOS.
