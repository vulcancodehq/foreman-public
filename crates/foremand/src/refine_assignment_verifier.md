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

Reply in at most ten lines with a `pass` or `revise` verdict and disputed points with file references. After those lines, quote the draft's open questions and any redesign proposals verbatim. Omit `Design needed:` lines from the quoted questions.
