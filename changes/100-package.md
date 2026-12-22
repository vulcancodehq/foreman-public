# feat(package): publish foreman to GitHub Packages with automatic releases

## What changed

Added a compiled package, CLI version output, contract version diagnostics, signed release automation, a PR-title gate, and install and release documentation.

## Why

Teams need a versioned install that works without a foreman source checkout.

## Decisions

Use the founder's private GitHub Packages channel. Build JavaScript only for packaging and keep the source CLI build-free for development. Release only when shipped content changes, with the first release at 0.1.0.
