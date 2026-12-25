# Verify the refinement draft

- Brief at `{{brief_path}}`
- Draft at `{{draft}}`
- Checkout at `{{checkout}}`
- Default-branch commit `{{main}}`

Apply the draft-verification checklist for your host at {{checklist_path}}. Read Git at the named commit. All file access is read-only. Only the coordinator runs Foreman, fetches Git refs or writes to GitHub.
<!-- host:claude -->

Use Read and read-only Bash commands.
<!-- /host -->
<!-- host:codex -->

Use read-only shell and file reads.
<!-- /host -->
<!-- host:agy -->

Use the read-only `research` subagent tools.
<!-- /host -->

Run `shasum -a 256` (or `sha256sum`) on the draft before you read it and again after your last check. If the digests differ, verify the changed draft again.

The coordinator decides from your reply without opening the draft, the brief or the source. Reply with these parts, omit the empty ones and keep each entry to a few lines:

- `Verdict: pass` or `Verdict: revise`. A `pass` has no disputed points.
- `Verified-SHA256: <digest>`, only with `pass`.
- `Disputed:` one entry per point with the draft text at issue, the evidence (`path#symbol` at the named commit, or the issue or brief text that settles it) and `Proposed ruling:` with the exact replacement wording or design.
- `Coordinator decides:` one line for each scope change, authority requirement and founder question, with your recommendation.
- The draft's open questions and redesign proposals, verbatim. Omit `Design needed:` lines from the quoted questions.
