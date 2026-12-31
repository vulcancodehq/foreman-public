# feat(investigate): add grounded private RFC drafting with --rfc

## What changed

- `foreman-investigate` accepts a leading `--rfc` flag. It pins `origin/<default>`, completes six grounding checks and writes a private `Research-only (unverified)` draft outside Git.
- `--rfc` is refused with `--issue`, `--question` or `--commit`. Without it, the skill answers questions as before and opens no RFC reference.
- Documentation tests reject local paths and credentials anywhere in `docs/rfcs/`.
- Skill tests check the investigate skill's commands in every file and on every host.

## Why

Founders need a repository investigation that checks blast radius, parity and production gates before it proposes a design. Checked-in RFCs reach the public mirror, so local paths and credentials must be caught before merge.

## Decisions

- The skill, not `foreman context`, parses `--rfc`; context still returns the raw arguments unchanged.
- The workflow ends at the private draft. Independent verification and RFC check-in are separate changes.
