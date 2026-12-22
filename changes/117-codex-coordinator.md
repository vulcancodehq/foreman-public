# feat(coordinator): support Codex with a restricted command broker

## What changed

`run`, `init`, and `doctor` select a Codex or Claude coordinator independently of implementer lanes. One canonical skill supports literal brief paths and both hosts; Codex metadata makes invocation explicit-only. Setup installs/checks each host's user skill location.

Codex uses a required command broker with complete argv/option validation, restricted native capabilities, never-ask/read-only permissions, token redaction and one read-only drafting child. Existing session serialization, pause, recording and process-group shutdown are shared.

## Why

Operators can run Codex coordinators and Codex implementer lanes without Claude Code, while preserving the coordinator's permission boundary.

## Decisions

The founder authorized the command broker in #117 on 2026-09-28. Codex hooks and execpolicy rules are not treated as a default-deny tool allow-list. The broker executes authorized operations outside the coordinator sandbox; it never executes a shell program. Model/provider and reasoning defaults are retained in temporary private profiles. CLI 0.158.0 is the verified minimum; local probes and synthetic injected-spawner tests avoid paid episodes and real tracker writes.
