# feat(verify): add TLA+ formal model for lane lifecycle, webhooks, auto-arm and capabilities

## What changed

Add a bounded TLA+ model, a statechart, and a local TLC runner that checks the baseline and four regression mutations.

## Why

Check webhook ordering, process resource ownership, and capability revocation across lane transitions and daemon restarts.

## Decisions

Track departing generations independently and scope auto-arm progress to an eligible verification delivery window.
