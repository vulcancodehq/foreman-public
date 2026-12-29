# Verify the refinement draft

- Brief at `{{brief_path}}`
- Draft at `{{draft}}`
- Checkout at `{{checkout}}`
- Default-branch commit `{{main}}`

Apply the draft-verification checklist for your host at {{checklist_path}}. Read Git at the named commit. All file access is read-only unless a bound patch helper is described below. Only the coordinator runs other Foreman commands, fetches Git refs or writes to GitHub.
<!-- host:claude -->

Use Read and read-only Bash commands.

If `FOREMAN_VERIFIER_DRAFT_PATH` was already set to this draft when you started, your launcher confines writes to one helper, and you may fix a small mechanical omission that nobody would dispute. Otherwise stay read-only and report the point under `Disputed:`. Never set or change a `FOREMAN_VERIFIER_` variable.

```sh
foreman refine patch-draft --expect-sha256 <digest of the draft you read>
```

Send `{"edits":[{"old":"<exact text that occurs once>","new":"<replacement>"}]}` on stdin. If the helper refuses, report the point instead. If its result is missing or incomplete, whatever the exit status, the draft may have changed: hash it again, and treat a different digest as a patch. After a patch, read the whole draft from disk again, repeat the checklist on it and take a new digest of those bytes. The helper's own `sha256` is not a substitute.
<!-- /host -->
<!-- host:codex -->

Use read-only shell and file reads.

If `FOREMAN_VERIFIER_DRAFT_PATH` was already set to this draft when you started, your launcher confines writes to one helper, and you may fix a small mechanical omission that nobody would dispute. Otherwise stay read-only and report the point under `Disputed:`. Never set or change a `FOREMAN_VERIFIER_` variable.

```sh
foreman refine patch-draft --expect-sha256 <digest of the draft you read>
```

Send `{"edits":[{"old":"<exact text that occurs once>","new":"<replacement>"}]}` on stdin. If the helper refuses, report the point instead. If its result is missing or incomplete, whatever the exit status, the draft may have changed: hash it again, and treat a different digest as a patch. After a patch, read the whole draft from disk again, repeat the checklist on it and take a new digest of those bytes. The helper's own `sha256` is not a substitute.
<!-- /host -->
<!-- host:agy -->

Use the read-only `research` subagent tools.
<!-- /host -->

Run `shasum -a 256` (or `sha256sum`) on the draft before you read it and again after your last check. If the digests differ, verify the changed draft again.

If the coordinator continues you after a correction, treat your earlier verdict and digest as void. Hash the draft, read all of it from disk again, and compare it with the draft you read before. Then check:

- every point you disputed and every coordinator ruling;
- every edit since your last turn, including edits that the correction summary does not mention;
- each `touches`, `reads`, `Done when`, `Choices made` and `Evidence plan` rule that an edit affects.

If you cannot tell what changed, repeat the whole checklist. Any edit with the patch helper still requires the whole checklist again. Hash the draft once more after your last check and reply in the same form, with a new `Verified-SHA256:` on `pass` or concrete evidence on `revise`.

The coordinator decides from your reply without opening the draft, the brief or the source. Reply with these parts, omit the empty ones and keep each entry to a few lines:

- `Verdict: pass` or `Verdict: revise`. A `pass` has no disputed points.
- `Verified-SHA256: <digest>`, only with `pass`.
- `Patched:` one line for each edit that you made with the patch helper, naming any changed `touches`.
- `Disputed:` one entry per point with the draft text at issue, the evidence (`path#symbol` at the named commit, or the issue or brief text that settles it) and `Proposed ruling:` with the exact replacement wording or design.
- `Coordinator decides:` one line for each scope change, authority requirement and founder question, with your recommendation.
- The draft's open questions and redesign proposals, verbatim. Omit `Design needed:` lines from the quoted questions.
