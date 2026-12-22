# feat(diagnostic): run bounded diagnostics in a credential-free account

## What changed

Add `run-diagnostic` with isolation probes, an independent checkout at a pinned commit, frozen setup, bounded argv attempts and retained local evidence. Document the macOS account setup and coordinator diagnosis workflow.

## Why

Coordinators need to test a hypothesis without modifying the source checkout or treating diagnostic evidence as post-merge acceptance.
