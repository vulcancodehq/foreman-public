# feat(investigate): check in approved RFCs and route them to filing

## What changed

- After a verified RFC settles, the founder can approve its check-in in a later message. `foreman-investigate` then opens a documentation-only PR from its own worktree and leaves the merge to the founder.
- An unverified RFC is not checked in without another verification pass or an explicit founder exception.
- `/foreman` routes RFC requests to `investigate` with a leading `--rfc`, and `foreman routes` reports what each mode writes.
- `/foreman-file` cites the RFC in the Epic, warns when it is not on the default branch yet and handles `epic-rfc-missing`.
- `README.md`, `docs/skills.md` and `docs/architecture.md` describe the path from a question to a filed Epic.

## Why

A verified RFC had no safe route from a private file to a reviewed specification and an Epic that cites it.

## Decisions

- The Founder Handoff shows the plan's SHA-256 digest, so a check-in can prove that it uses the approved text. A formatter change needs approval too.
- RFC PRs are a standing exception to auto-merge in `AGENTS.md`.
