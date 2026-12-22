# feat(lanes): enforce exact Node pins at launch

## What changed

Foreman pins Node 26.12.0 and requires Node 26 or later. Doctor compares exact Node pins exactly, and launch refuses a known mismatch against a three-part Node pin before composing a prompt. Other toolchain findings retain their reporting behavior.

Setup documents one shared, pinned Homebrew installation for every test-running account.

## Why

Lanes and CI must test the same runtime, without drifting when Homebrew upgrades.
