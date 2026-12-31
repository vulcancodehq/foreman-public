# feat(investigate): verify RFC drafts with other models in hc

## What changed

- `foreman-investigate --rfc` continues from its private draft into independent verification by models from other families, run in interactive `hc` terminals.
- Verifier defaults come from `foreman roles show --json`. The request can override models and efforts.
- Each verifier works in its own directory against the pinned commit. Findings are reconciled in up to two rounds by default, and the run ends with a private plan and a four-part Founder Handoff.
- Without `hc`, the session asks before it keeps the draft unverified or uses a same-family subagent.

## Why

A model that checks its own proposals and citations shares its own blind spots.

## Decisions

- Verification reuses `hc` terminals and adds no Foreman command or daemon call.
- Only Codex verifiers are sandboxed. Claude and Antigravity verifiers skip permission prompts and are kept read-only by their brief, which the setup summary discloses.
- The run stays read-only on the repository and GitHub. RFC check-in is a separate change.
